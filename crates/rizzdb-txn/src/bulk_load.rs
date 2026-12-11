//! Direct-run bulk load and batched-transaction fallback (`ADR-0051`).

use rizzdb_base::locks::ranked;
use rizzdb_base::sync::Ordering;
use rizzdb_core::{Error, Result, TableId, Timestamp};
use rizzdb_log::components::write_system_file;
use rizzdb_log::manifest::{EditOp, ManifestEdit, TableComponent};

use crate::authority::{ComponentEdit, lock_manifest};
use crate::{EngineInner, locks};

/// Retires files created by an aborted direct-run bulk load when dropped without installation.
struct BulkFileGuard {
    queue: rizzdb_log::checkpoint::RetireQueue,
    files: Vec<(rizzdb_log::files::FileId, rizzdb_log::files::FileKind)>,
    installed: bool,
}

impl Drop for BulkFileGuard {
    fn drop(&mut self) {
        if !self.installed && !self.files.is_empty() {
            self.queue.retire_all(self.files.iter().copied());
        }
    }
}

impl EngineInner {
    /// Bulk-loads `rows` into `table`, returning the number of rows loaded.
    ///
    /// When `table` is an empty LSM or column-primary table with storage active, no indexes on
    /// `table`, no persisted derived bitmap entries in the manifest, and no active online backup
    /// hold (`ADR-0040`, `ADR-0051`), rows are validated and streamed directly into sorted
    /// deep-level (`LEVELS - 1`) `Tree::Rows` and `Tree::Keys` runs and installed atomically
    /// through the manifest (skipping WAL row frames, memtable inserts, L0 flushes, and L0→L1
    /// compaction) while preserving full crash atomicity and MVCC snapshot isolation. Otherwise
    /// falls back to WAL-logged batched transactions of 5,000 rows each.
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `Closed`, `Poisoned`, `DuplicateKey`, `ArityMismatch`, `TypeMismatch`,
    /// `NullViolation`, `WriteConflict` (if a concurrent commit or online backup hold raced during
    /// a direct bulk load), or a storage/manifest I/O error.
    pub fn bulk_load(
        &self,
        table: TableId,
        rows: impl IntoIterator<Item = rizzdb_core::Row>,
    ) -> Result<usize> {
        let gate = self.close.enter()?;
        let eligible_lsm = {
            let snap = self.catalog_snapshot();
            let def = snap
                .catalog
                .table_def(snap.catalog.latest_catalog_version(), table)?;
            let tbl = snap.table(table).clone();
            if def.storage.is_lsm()
                && let Some(lsm) = tbl.storage().cloned()
                && lsm.can_bulk_load()
            {
                Some((def.clone(), lsm))
            } else {
                None
            }
        };
        let Some((def, lsm)) = eligible_lsm else {
            drop(gate);
            return self.bulk_load_batched(table, rows);
        };
        // Avoid an unnecessary flushing checkpoint when a backup hold is already active.
        if lock_manifest(&self.checkpoint.manifest)
            .0
            .has_active_holds()
        {
            drop(gate);
            return self.bulk_load_batched(table, rows);
        }

        // Bring all existing tables and manifest entries up to a clean checkpoint before
        // installing direct runs at `t0 + 1`.
        self.checkpoint_flushing()?;

        let _rank = ranked(locks::rank::CHECKPOINT_RUN);
        let _run = self
            .checkpoint
            .checkpoint_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let (t0, load_ts, history, next_txn_id, still_ok) = {
            let Some(section) = self.commit_section() else {
                return Err(Error::Poisoned);
            };
            if self.poisoned.load(Ordering::Acquire) || section.durable.poisoned() {
                return Err(Error::Poisoned);
            }
            let meta = section.durable.meta();
            let has_index = meta.indexes.values().any(|(ix, _)| ix.table == table);
            let cur_def_matches = meta.tables.get(&table).is_some_and(|m| m.def == def)
                && !meta.lifecycle.table_dropped.contains_key(&table);
            let t0 = Timestamp::new(self.commit.assigned_ts.load(Ordering::Acquire));
            let live_other_tables: Vec<TableId> = meta
                .tables
                .keys()
                .copied()
                .filter(|&id| id != table)
                .collect();
            let history = section.history.clone();
            let next_txn_id = meta.next_txn_id;
            // Release `COMMIT` (rank 5) before acquiring `MANIFEST` (rank 6).
            drop(section);
            let manifest_ok = {
                let (m, _mrank) = lock_manifest(&self.checkpoint.manifest);
                let cur = m.current();
                cur.checkpoint_ts == t0
                    && cur.derived.is_empty()
                    && !m.has_active_holds()
                    && cur
                        .tables
                        .iter()
                        .all(|(&id, comp)| id == table || comp.replay_from() == t0)
                    && live_other_tables
                        .iter()
                        .all(|id| cur.tables.contains_key(id))
            };
            // ADR-0040 / ADR-0051: never bypass the WAL while an online backup holds an older
            // manifest or any other table lags `t0` in the manifest (raising its `replay_from`
            // would skip WAL-only commits); fall back to WAL-logged `bulk_load_batched` instead.
            let ok = manifest_ok && !has_index && cur_def_matches && lsm.can_bulk_load();
            (t0, t0.next(), history, next_txn_id, ok)
        };
        if !still_ok {
            drop(_run);
            drop(_rank);
            drop(gate);
            return self.bulk_load_batched(table, rows);
        }

        let retire_queue = lock_manifest(&self.checkpoint.manifest).0.retire_queue();
        let mut guard = BulkFileGuard {
            queue: retire_queue,
            files: Vec::new(),
            installed: false,
        };
        let mut run_ids = Vec::new();
        let write_res = lsm.bulk_load_write(
            &def,
            load_ts,
            rows,
            &self.checkpoint.manifest,
            self.tasks.executor.as_deref(),
            &mut run_ids,
        );
        guard.files.extend(
            run_ids
                .into_iter()
                .map(|id| (id, rizzdb_log::files::FileKind::Run)),
        );
        let built = write_res?;
        if built.count == 0 {
            return Ok(0);
        }

        const MAX_DIRECT_PUBLISH_ROWS: u64 = 5_000;
        let bulk_txn_id =
            rizzdb_core::TxnId::new(self.snapshots.next_txn_id.fetch_add(1, Ordering::Relaxed));
        let sys_next_txn_id =
            next_txn_id.max(rizzdb_core::TxnId::new(bulk_txn_id.get().saturating_add(1)));

        let sys_id = lock_manifest(&self.checkpoint.manifest).0.allocate()?;
        guard
            .files
            .push((sys_id, rizzdb_log::files::FileKind::System));
        let system = write_system_file(
            self.vfs.as_ref(),
            sys_id,
            load_ts,
            sys_next_txn_id,
            &history,
        )?;
        self.vfs.sync_dir()?;
        let (entry, version) = lsm.open_bulk_runs(load_ts, &built)?;

        // Hold `bulk_gate` exclusively (rank 4) across manifest install (rank 6) and commit
        // watermark advancement (rank 5) so no commit or new subscription can interleave at
        // `load_ts` or `load_ts + 1`, while never holding `COMMIT` across `MANIFEST`.
        let installed_entry = {
            let _bulk_rank = ranked(locks::rank::BULK_GATE);
            let _bulk_write = rizzdb_base::sync::write(&self.commit.bulk_gate);
            let (has_live_subs, cat_ver) = {
                let Some(mut s) = self.commit_section_under_bulk_gate() else {
                    return Err(Error::Poisoned);
                };
                if self.poisoned.load(Ordering::Acquire) || s.durable.poisoned() {
                    return Err(Error::Poisoned);
                }
                s.subscriptions.retain(|sub| !sub.disconnected());
                (
                    !s.subscriptions.is_empty(),
                    s.durable.meta().catalog_version,
                )
            };
            let direct_ok = self.commit.assigned_ts.load(Ordering::Acquire) == t0.get()
                && self.commit.visible_ts.load(Ordering::Acquire) == t0.get()
                && lsm.can_bulk_load()
                && (!has_live_subs || built.count <= MAX_DIRECT_PUBLISH_ROWS);

            let published_record = if direct_ok && has_live_subs {
                let mut mutations = Vec::with_capacity(usize::try_from(built.count).unwrap_or(0));
                let mut seq = 0u64;
                crate::lsm::LsmAuthority::read_bulk_rows(&version, load_ts, 5_000, |batch| {
                    for row in batch {
                        mutations.push(rizzdb_log::RowMutation {
                            table,
                            row_id: rizzdb_core::RowId::new(seq),
                            op: rizzdb_log::MutationOp::Put(row),
                        });
                        seq += 1;
                    }
                    Ok(())
                })?;
                Some(rizzdb_log::Record::Commit(rizzdb_log::CommitRecord {
                    commit_ts: load_ts,
                    txn_id: bulk_txn_id,
                    catalog_version: cat_ver,
                    mutations,
                }))
            } else {
                None
            };

            let installed = if direct_ok {
                let (mut manifest, _mrank) = lock_manifest(&self.checkpoint.manifest);
                let previous = manifest.current();
                // Re-check every direct-install invariant under both `bulk_gate` and `manifest`
                // (strictly ordered with `Checkpointer::hold`, commits, and other tables'
                // `replay_from`, ADR-0040 / ADR-0051). Claim sequences `0..built.count`
                // atomically before installing so no concurrent `Txn::insert` can collide.
                let manifest_ready = previous.checkpoint_ts == t0
                    && previous.derived.is_empty()
                    && !manifest.has_active_holds()
                    && previous
                        .tables
                        .iter()
                        .all(|(&id, comp)| id == table || comp.replay_from() == t0)
                    && lsm.try_claim_bulk_sequence(built.count);
                if manifest_ready {
                    let mut ops = vec![EditOp::Checkpoint {
                        checkpoint_ts: load_ts,
                        system,
                    }];
                    if previous.tables.contains_key(&table) {
                        ops.push(EditOp::Table {
                            table,
                            edit: ComponentEdit::AddL0Runs {
                                runs: Vec::new(),
                                indexes: Vec::new(),
                                ts: load_ts,
                                next_sequence: built.count,
                                live_bytes: built.live_bytes,
                            },
                        });
                        ops.push(EditOp::Table {
                            table,
                            edit: ComponentEdit::ApplyLevelEdit {
                                tree: rizzdb_log::manifest::LsmTreeKind::Rows,
                                removed: Vec::new(),
                                level: rizzdb_lsm::LEVELS - 1,
                                added: built.rows.clone(),
                            },
                        });
                        ops.push(EditOp::Table {
                            table,
                            edit: ComponentEdit::ApplyLevelEdit {
                                tree: rizzdb_log::manifest::LsmTreeKind::Keys,
                                removed: Vec::new(),
                                level: rizzdb_lsm::LEVELS - 1,
                                added: built.keys.clone(),
                            },
                        });
                    } else {
                        ops.push(EditOp::Table {
                            table,
                            edit: ComponentEdit::Replace(TableComponent::Lsm(entry.clone())),
                        });
                    }
                    for (&other_id, comp) in &previous.tables {
                        if other_id == table {
                            continue;
                        }
                        let next_seq = match comp {
                            TableComponent::Lsm(e) => e.next_sequence,
                            TableComponent::FullState(e) => e.next_sequence,
                        };
                        ops.push(EditOp::Table {
                            table: other_id,
                            edit: ComponentEdit::RaiseReplayFrom {
                                ts: load_ts,
                                next_sequence: next_seq,
                            },
                        });
                    }
                    manifest.install_edit(&ManifestEdit::new(ops))?;
                    guard.installed = true;
                    let snap = self.catalog_snapshot();
                    for (&other_id, t) in &snap.tables {
                        if other_id != table
                            && let Some(comp) = manifest.current().tables.get(&other_id)
                        {
                            t.durable.installed(comp);
                            t.durable.checkpoint_installed(load_ts);
                        }
                    }
                    Some(match manifest.current().tables.get(&table) {
                        Some(TableComponent::Lsm(e)) => e.clone(),
                        _ => entry,
                    })
                } else {
                    None
                }
            } else {
                None
            };

            if let Some(installed_entry) = installed {
                let wal_now = self
                    .commit
                    .wal_appended
                    .load(std::sync::atomic::Ordering::Relaxed);
                // `MANIFEST-*` has already durably committed `load_ts` on disk: always install the
                // matching in-memory LSM version, conflict horizon, commit-stream notification,
                // and `visible_ts` so live read-only snapshots never diverge from durable state
                // even if rolling the next empty WAL segment for future commits fails and poisons
                // the engine (ADR-0003, ADR-0051).
                let Some(mut section) = self.commit_section_under_bulk_gate() else {
                    lsm.install_bulk_load(installed_entry, version, load_ts, wal_now);
                    self.commit
                        .assigned_ts
                        .store(load_ts.get(), Ordering::Release);
                    self.commit
                        .durable_ts
                        .fetch_max(load_ts.get(), Ordering::AcqRel);
                    self.commit
                        .visible_ts
                        .store(load_ts.get(), Ordering::Release);
                    self.poison();
                    return Ok(usize::try_from(built.count).expect("row count fits usize"));
                };
                let wal_advance = section.durable.advance_for_bulk_load(
                    table,
                    load_ts,
                    built.count,
                    sys_next_txn_id,
                );
                // Record a table-level conflict horizon so any transaction that began before
                // `load_ts` and writes to `table` fails with `WriteConflict` instead of inserting
                // a duplicate primary key (ADR-0051).
                section.conflicts.record_bulk_load(table, load_ts);
                self.lsm_env
                    .counters
                    .set_conflict_bytes(section.conflicts.heap_bytes());
                lsm.install_bulk_load(installed_entry, version, load_ts, wal_now);
                self.note_durable_append(&section, load_ts);
                // ADR-0003: queue any commit-stream notifications before `visible_ts` advances.
                if let Some(ref rec) = published_record {
                    section.publish(rec, &[]);
                }
                self.commit
                    .visible_ts
                    .store(load_ts.get(), Ordering::Release);
                if wal_advance.is_err() {
                    self.poison();
                }
                drop(section);
                self.reconcile_memory_budget();
                return Ok(usize::try_from(built.count).expect("row count fits usize"));
            }
            // Fall through with `version` intact to replay the already-validated rows through
            // WAL-logged batched transactions (ADR-0051).
            version
        };

        // Direct install raced with a concurrent commit, backup hold, or sequence allocation:
        // release the checkpoint lock, stream the staged runs into normal MVCC batches, then
        // retire the unused temporary files on drop of `guard`.
        drop(_run);
        drop(_rank);
        let loaded = self.bulk_load_batched_from_version(table, &installed_entry, load_ts);
        drop(installed_entry);
        drop(guard);
        drop(gate);
        loaded
    }

    fn bulk_load_batched_from_version(
        &self,
        table: TableId,
        version: &rizzdb_lsm::Version,
        load_ts: Timestamp,
    ) -> Result<usize> {
        const BATCH: usize = 5_000;
        let mut total = 0usize;
        crate::lsm::LsmAuthority::read_bulk_rows(version, load_ts, BATCH, |batch| {
            let n = batch.len();
            let mut tx = self.begin();
            for row in batch {
                tx.insert(table, row)?;
            }
            tx.commit()?;
            total += n;
            Ok(())
        })?;
        Ok(total)
    }

    fn bulk_load_batched(
        &self,
        table: TableId,
        rows: impl IntoIterator<Item = rizzdb_core::Row>,
    ) -> Result<usize> {
        const BATCH: usize = 5_000;
        let mut iter = rows.into_iter().peekable();
        let mut total = 0usize;
        while iter.peek().is_some() {
            let mut tx = self.begin();
            let mut in_batch = 0usize;
            while in_batch < BATCH
                && let Some(row) = iter.next()
            {
                tx.insert(table, row)?;
                in_batch += 1;
            }
            tx.commit()?;
            total += in_batch;
        }
        Ok(total)
    }
}
