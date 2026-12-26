//! Direct-run bulk load and batched-transaction fallback (`ADR-0051`).

use rizzdb_core::{CatalogVersion, Error, Result, TableId, Timestamp};
use rizzdb_log::components::write_system_file;
use rizzdb_log::manifest::{EditOp, ManifestEdit, TableComponent};
use rizzdb_sync::locks::ranked;
use rizzdb_sync::sync::Ordering;

use crate::authority::{ComponentEdit, lock_manifest};
use crate::{EngineInner, locks};

/// Retires files created by an aborted direct-run bulk load when dropped without installation.
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
struct BulkFileGuard {
    queue: rizzdb_log::checkpoint::RetireQueue,
    pool: std::sync::Arc<rizzdb_log::FilePool>,
    files: Vec<(rizzdb_log::files::FileId, rizzdb_log::files::FileKind)>,
    installed: bool,
}

impl Drop for BulkFileGuard {
    fn drop(&mut self) {
        if !self.installed && !self.files.is_empty() {
            for &(id, kind) in &self.files {
                self.pool.forget(id, kind);
            }
            self.queue.retire_all(self.files.iter().copied());
        }
    }
}

/// Atomicity and execution policy for [`EngineInner::bulk_load_with_mode`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum BulkLoadMode {
    /// Attempt the single-atomic-manifest direct-run path (`ADR-0051`) and fall back to
    /// WAL-logged 5,000-row transactions if the table is ineligible or a concurrent write races.
    /// The fallback commits in multiple transactions and is therefore not all-or-nothing atomic.
    #[default]
    BestEffort,
    /// Require all-or-nothing atomicity: attempt the single-atomic-manifest direct-run path
    /// (`ADR-0051`), and if the table is ineligible or a concurrent write/backup hold races,
    /// fall back to a **single** WAL-logged transaction ([`BulkLoadPath::SingleTxnAtomic`]).
    /// A failing or aborted load always commits zero rows.
    Atomic,
    /// Require the single-atomic-manifest direct-run path. Returns `Error::Unsupported` if the
    /// table/engine is ineligible (non-empty, indexed, `Reference`, or in-memory),
    /// `Error::UnknownTable` if concurrently dropped, or `Error::WriteConflict` if a concurrent
    /// commit, schema change, active backup hold, or large commit-stream subscription prevents
    /// direct install — leaving zero rows committed.
    DirectOnly,
}

/// Which execution path [`EngineInner::bulk_load_with_mode`] used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BulkLoadPath {
    /// All rows were installed atomically at one timestamp via a single manifest edit.
    DirectAtomic,
    /// All rows were committed atomically in one WAL-logged MVCC transaction.
    SingleTxnAtomic,
    /// Rows were replayed through WAL-logged 5,000-row transactions (non-atomic across batches).
    BatchedNonAtomic,
}

/// Outcome of [`EngineInner::bulk_load_with_mode`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BulkLoadReport {
    /// Number of rows loaded.
    pub rows: usize,
    /// Whether the load ran on the atomic direct path, single-txn atomic fallback, or batched fallback.
    pub path: BulkLoadPath,
}

impl EngineInner {
    /// Bulk-loads `rows` into `table` using [`BulkLoadMode::BestEffort`], returning the number of
    /// rows loaded.
    ///
    /// On an eligible empty, unindexed LSM or column-primary table with no active backup hold,
    /// rows are installed atomically in one manifest edit (`ADR-0051`). Otherwise falls back to
    /// WAL-logged 5,000-row transactions (non-atomic across batches). Callers that require
    /// all-or-nothing atomicity or need to observe which path ran should use
    /// [`EngineInner::bulk_load_with_mode`].
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `Closed`, `Poisoned`, `DuplicateKey`, `ArityMismatch`, `TypeMismatch`,
    /// `NullViolation`, or a storage/manifest I/O error.
    pub fn bulk_load(
        &self,
        table: TableId,
        rows: impl IntoIterator<Item = rizzdb_core::Row>,
    ) -> Result<usize> {
        self.bulk_load_with_mode(table, rows, BulkLoadMode::BestEffort)
            .map(|r| r.rows)
    }

    /// Returns `true` when `table` is currently eligible for a direct-run atomic bulk load
    /// (empty unindexed LSM/column table with no active backup holds).
    pub fn can_direct_bulk_load(&self, table: TableId) -> bool {
        let Ok(_gate) = self.close.enter() else {
            return false;
        };
        let snap = self.catalog_snapshot();
        let Ok(def) = snap
            .catalog
            .table_def(snap.catalog.latest_catalog_version(), table)
        else {
            return false;
        };
        if !def.storage.is_lsm() {
            return false;
        }
        let has_index = snap
            .catalog
            .live_indexes_of(snap.catalog.latest_catalog_version(), table)
            .into_iter()
            .any(|ix| def.primary_key_index != Some(ix));
        if has_index {
            return false;
        }
        let tbl = snap.table(table);
        let can_bulk = tbl.storage().is_some_and(|lsm| lsm.can_bulk_load());
        if !can_bulk {
            return false;
        }
        !lock_manifest(&self.checkpoint.manifest)
            .0
            .has_active_holds()
    }

    /// Bulk-loads `rows` into `table` under `mode`, returning both the loaded row count and the
    /// execution path ([`BulkLoadPath::DirectAtomic`] vs [`BulkLoadPath::BatchedNonAtomic`]).
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `Closed`, `Poisoned`, `DuplicateKey`, `ArityMismatch`, `TypeMismatch`,
    /// `NullViolation`, `Unsupported` (under [`BulkLoadMode::DirectOnly`] when the table/storage
    /// is ineligible), `WriteConflict` (under [`BulkLoadMode::DirectOnly`] when a concurrent
    /// commit or backup hold races before install), or a storage/manifest I/O error.
    pub fn bulk_load_with_mode(
        &self,
        table: TableId,
        rows: impl IntoIterator<Item = rizzdb_core::Row>,
        mode: BulkLoadMode,
    ) -> Result<BulkLoadReport> {
        self.bulk_load_try_with_mode(table, rows.into_iter().map(Ok), mode)
    }

    /// Fallible variant of [`Self::bulk_load_with_mode`] accepting a stream of `Result<Row>`.
    ///
    /// Any error returned by `rows` aborts staging before manifest installation and retires any
    /// temporary run files cleanly (`ADR-0051`).
    pub fn bulk_load_try_with_mode(
        &self,
        table: TableId,
        rows: impl IntoIterator<Item = Result<rizzdb_core::Row>>,
        mode: BulkLoadMode,
    ) -> Result<BulkLoadReport> {
        self.bulk_load_try_with_mode_checked(table, None, rows, mode)
    }

    /// Variant of [`Self::bulk_load_try_with_mode`] that atomically verifies the live catalog
    /// version still equals `expected_catalog_version` (when `Some`) before committing or
    /// installing staged runs, returning [`Error::SchemaChanged`] if concurrent DDL raced with
    /// caller-side row mapping (`ADR-0051`).
    pub fn bulk_load_try_with_mode_checked(
        &self,
        table: TableId,
        expected_catalog_version: Option<rizzdb_core::CatalogVersion>,
        rows: impl IntoIterator<Item = Result<rizzdb_core::Row>>,
        mode: BulkLoadMode,
    ) -> Result<BulkLoadReport> {
        self.bulk_load_try_with_mode_bounded(
            table,
            expected_catalog_version,
            None,
            None,
            rows,
            mode,
        )
    }

    /// Variant of [`Self::bulk_load_try_with_mode_checked`] that also bounds the in-memory
    /// primary-key sorting buffer (`max_key_buf_bytes`, spilling sorted temporary runs to disk
    /// above that threshold) and polls `cancel` during key sorting/merging and fallback writes.
    pub fn bulk_load_try_with_mode_bounded(
        &self,
        table: TableId,
        expected_catalog_version: Option<rizzdb_core::CatalogVersion>,
        max_key_buf_bytes: Option<usize>,
        cancel: Option<&dyn Fn() -> Result<()>>,
        rows: impl IntoIterator<Item = Result<rizzdb_core::Row>>,
        mode: BulkLoadMode,
    ) -> Result<BulkLoadReport> {
        let gate = self.close.enter()?;
        let eligible_lsm = {
            let snap = self.catalog_snapshot();
            let latest_ver = snap.catalog.latest_catalog_version();
            if expected_catalog_version.is_some_and(|exp| {
                !snap
                    .catalog
                    .table_schema_unchanged_since(exp, latest_ver, table)
            }) {
                return Err(Error::SchemaChanged { table });
            }
            let def = snap.catalog.table_def(latest_ver, table)?;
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
            return match mode {
                BulkLoadMode::DirectOnly => Err(Error::Unsupported {
                    message: "direct atomic bulk_load requires an empty unindexed LSM table"
                        .to_owned(),
                }),
                BulkLoadMode::Atomic => self
                    .bulk_load_single_txn(table, expected_catalog_version, cancel, rows)
                    .map(|rows| BulkLoadReport {
                        rows,
                        path: BulkLoadPath::SingleTxnAtomic,
                    }),
                BulkLoadMode::BestEffort => self
                    .bulk_load_batched(table, expected_catalog_version, cancel, rows)
                    .map(|rows| BulkLoadReport {
                        rows,
                        path: BulkLoadPath::BatchedNonAtomic,
                    }),
            };
        };
        // Avoid an unnecessary flushing checkpoint when a backup hold is already active.
        if lock_manifest(&self.checkpoint.manifest)
            .0
            .has_active_holds()
        {
            drop(gate);
            return match mode {
                BulkLoadMode::DirectOnly => Err(Error::WriteConflict {
                    table,
                    target: rizzdb_core::ConflictTarget::Key(rizzdb_core::Key::from_bytes(&[])),
                }),
                BulkLoadMode::Atomic => self
                    .bulk_load_single_txn(table, expected_catalog_version, cancel, rows)
                    .map(|rows| BulkLoadReport {
                        rows,
                        path: BulkLoadPath::SingleTxnAtomic,
                    }),
                BulkLoadMode::BestEffort => self
                    .bulk_load_batched(table, expected_catalog_version, cancel, rows)
                    .map(|rows| BulkLoadReport {
                        rows,
                        path: BulkLoadPath::BatchedNonAtomic,
                    }),
            };
        }

        // Pre-check table eligibility and capture target `t0` without holding `checkpoint_run`
        // or forcing a checkpoint before streaming input rows. This ensures slow wire `COPY`
        // streams never hold `checkpoint_run` across network I/O and empty streams perform zero
        // checkpoints or manifest writes (ADR-0051).
        let (t0, load_ts, pre_ok, has_index, table_dropped, cur_def_matches, can_bulk) = {
            let Some(section) = self.commit_section() else {
                return Err(Error::Poisoned);
            };
            if self.close.is_poisoned() || section.durable.poisoned() {
                return Err(Error::Poisoned);
            }
            let meta = section.durable.meta();
            if expected_catalog_version.is_some_and(|exp| {
                !section.catalog.catalog.table_schema_unchanged_since(
                    exp,
                    meta.catalog_version,
                    table,
                )
            }) {
                return Err(Error::SchemaChanged { table });
            }
            let has_index = meta
                .indexes
                .values()
                .any(|(ix, _)| ix.table == table && Some(ix.id) != def.primary_key_index);
            let table_dropped = meta.lifecycle.table_dropped.contains_key(&table)
                || !meta.tables.contains_key(&table);
            let cur_def_matches =
                !table_dropped && meta.tables.get(&table).is_some_and(|m| m.def == def);
            let t0 = Timestamp::new(self.commit.assigned_ts.load(Ordering::Acquire));
            drop(section);
            let can_bulk = lsm.can_bulk_load();
            let ok = !has_index && cur_def_matches && can_bulk;
            (
                t0,
                t0.next(),
                ok,
                has_index,
                table_dropped,
                cur_def_matches,
                can_bulk,
            )
        };
        if !pre_ok {
            drop(gate);
            if mode == BulkLoadMode::DirectOnly {
                if table_dropped {
                    return Err(Error::UnknownTable { table });
                }
                if !cur_def_matches {
                    return Err(Error::WriteConflict {
                        table,
                        target: rizzdb_core::ConflictTarget::Key(rizzdb_core::Key::from_bytes(&[])),
                    });
                }
                if has_index || !can_bulk {
                    return Err(Error::Unsupported {
                        message: "direct atomic bulk_load requires an empty unindexed LSM table"
                            .to_owned(),
                    });
                }
                return Err(Error::WriteConflict {
                    table,
                    target: rizzdb_core::ConflictTarget::Key(rizzdb_core::Key::from_bytes(&[])),
                });
            }
            if mode == BulkLoadMode::Atomic {
                return self
                    .bulk_load_single_txn(table, expected_catalog_version, cancel, rows)
                    .map(|rows| BulkLoadReport {
                        rows,
                        path: BulkLoadPath::SingleTxnAtomic,
                    });
            }
            return self
                .bulk_load_batched(table, expected_catalog_version, cancel, rows)
                .map(|rows| BulkLoadReport {
                    rows,
                    path: BulkLoadPath::BatchedNonAtomic,
                });
        }

        let retire_queue = lock_manifest(&self.checkpoint.manifest).0.retire_queue();
        let file_pool = std::sync::Arc::clone(self.lsm_env.files.pool());
        let mut guard = BulkFileGuard {
            queue: retire_queue.clone(),
            pool: std::sync::Arc::clone(&file_pool),
            files: Vec::new(),
            installed: false,
        };
        // Spill runs written during bounded external-merge primary-key sorting are never installed
        // into the manifest and must always be retired when bulk_load exits (success or error).
        let mut spill_guard = BulkFileGuard {
            queue: retire_queue.clone(),
            pool: file_pool,
            files: Vec::new(),
            installed: false,
        };
        let mut run_ids = Vec::new();
        let mut spill_ids = Vec::new();
        let mut blob_ids = Vec::new();
        let write_res = lsm.bulk_load_write(
            &def,
            load_ts,
            rows,
            &self.checkpoint.manifest,
            &retire_queue,
            self.tasks.executor.as_deref(),
            max_key_buf_bytes,
            self.config.inline_value_threshold,
            cancel,
            &mut run_ids,
            &mut spill_ids,
            &mut blob_ids,
        );
        guard.files.extend(
            run_ids
                .into_iter()
                .map(|id| (id, rizzdb_log::files::FileKind::Run)),
        );
        guard.files.extend(
            blob_ids
                .into_iter()
                .map(|id| (id, rizzdb_log::files::FileKind::Blob)),
        );
        spill_guard.files.extend(
            spill_ids
                .into_iter()
                .map(|id| (id, rizzdb_log::files::FileKind::Run)),
        );
        drop(spill_guard);
        let built = write_res?;
        if built.count == 0 {
            return Ok(BulkLoadReport {
                rows: 0,
                path: BulkLoadPath::DirectAtomic,
            });
        }

        // All input rows are now staged on disk (network I/O is finished). If no concurrent commit
        // advanced `assigned_ts` while streaming, bring existing tables/manifest entries up to `t0`
        // only when needed before acquiring `checkpoint_run` for installation.
        if self.commit.assigned_ts.load(Ordering::Acquire) == t0.get() {
            let needs_checkpoint = {
                let (m, _mrank) = lock_manifest(&self.checkpoint.manifest);
                let cur = m.current();
                cur.checkpoint_ts != t0
                    || !cur.derived.is_empty()
                    || cur.index_segments.values().any(|e| e.replay_from != t0)
                    || cur
                        .tables
                        .iter()
                        .any(|(&id, comp)| id != table && comp.replay_from() != t0)
            };
            if needs_checkpoint {
                self.checkpoint_flushing()?;
            }
        }

        let _rank = ranked(locks::rank::CHECKPOINT_RUN);
        let _run = self
            .checkpoint
            .checkpoint_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let (history, next_txn_id, still_ok, has_index, table_dropped, cur_def_matches, can_bulk) = {
            let Some(section) = self.commit_section() else {
                return Err(Error::Poisoned);
            };
            if self.close.is_poisoned() || section.durable.poisoned() {
                return Err(Error::Poisoned);
            }
            let meta = section.durable.meta();
            if expected_catalog_version.is_some_and(|exp| {
                !section.catalog.catalog.table_schema_unchanged_since(
                    exp,
                    meta.catalog_version,
                    table,
                )
            }) {
                drop(section);
                drop(_run);
                drop(_rank);
                drop(guard);
                drop(gate);
                return Err(Error::SchemaChanged { table });
            }
            let has_index = meta
                .indexes
                .values()
                .any(|(ix, _)| ix.table == table && Some(ix.id) != def.primary_key_index);
            let table_dropped = meta.lifecycle.table_dropped.contains_key(&table)
                || !meta.tables.contains_key(&table);
            let cur_def_matches =
                !table_dropped && meta.tables.get(&table).is_some_and(|m| m.def == def);
            let ts_unchanged = self.commit.assigned_ts.load(Ordering::Acquire) == t0.get()
                && self.commit.visible_ts.load(Ordering::Acquire) == t0.get();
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
            let manifest_ok = if ts_unchanged {
                let (m, _mrank) = lock_manifest(&self.checkpoint.manifest);
                let cur = m.current();
                cur.checkpoint_ts == t0
                    && cur.derived.is_empty()
                    && cur
                        .index_segments
                        .values()
                        .all(|e| e.table != table && e.replay_from == t0)
                    && !m.has_active_holds()
                    && cur
                        .tables
                        .iter()
                        .all(|(&id, comp)| id == table || comp.replay_from() == t0)
                    && live_other_tables
                        .iter()
                        .all(|id| cur.tables.contains_key(id))
            } else {
                false
            };
            // ADR-0040 / ADR-0051: never bypass the WAL while an online backup holds an older
            // manifest or any other table lags `t0` in the manifest (raising its `replay_from`
            // would skip WAL-only commits); fall back to WAL-logged replay instead.
            let can_bulk = lsm.can_bulk_load();
            let ok = ts_unchanged && manifest_ok && !has_index && cur_def_matches && can_bulk;
            (
                history,
                next_txn_id,
                ok,
                has_index,
                table_dropped,
                cur_def_matches,
                can_bulk,
            )
        };
        if !still_ok {
            drop(_run);
            drop(_rank);
            if table_dropped {
                drop(guard);
                drop(gate);
                return Err(Error::UnknownTable { table });
            }
            if mode == BulkLoadMode::DirectOnly {
                drop(guard);
                drop(gate);
                if !cur_def_matches {
                    return Err(Error::WriteConflict {
                        table,
                        target: rizzdb_core::ConflictTarget::Key(rizzdb_core::Key::from_bytes(&[])),
                    });
                }
                if has_index || !can_bulk {
                    return Err(Error::Unsupported {
                        message: "direct atomic bulk_load requires an empty unindexed LSM table"
                            .to_owned(),
                    });
                }
                return Err(Error::WriteConflict {
                    table,
                    target: rizzdb_core::ConflictTarget::Key(rizzdb_core::Key::from_bytes(&[])),
                });
            }
            let (_, version) = lsm.open_bulk_runs(load_ts, &built)?;
            let (loaded, path) = if mode == BulkLoadMode::Atomic {
                (
                    self.bulk_load_single_txn_from_version(
                        table,
                        expected_catalog_version,
                        &version,
                        load_ts,
                        cancel,
                    ),
                    BulkLoadPath::SingleTxnAtomic,
                )
            } else {
                (
                    self.bulk_load_batched_from_version(
                        table,
                        expected_catalog_version,
                        &version,
                        load_ts,
                        cancel,
                    ),
                    BulkLoadPath::BatchedNonAtomic,
                )
            };
            drop(version);
            drop(guard);
            drop(gate);
            return loaded.map(|rows| BulkLoadReport { rows, path });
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
        // watermark advancement (rank 5) via `CommitFence` so no commit or new subscription can
        // interleave at `load_ts` or `load_ts + 1`, while never holding `COMMIT` across
        // `MANIFEST`.
        let installed_entry = {
            let (fence, snap) = crate::commit_fence::CommitFence::enter_exclusive_manifest(self)?;
            let has_live_subs = snap.has_live_subs;
            if expected_catalog_version.is_some_and(|exp| {
                !self
                    .catalog_snapshot()
                    .catalog
                    .table_schema_unchanged_since(exp, snap.catalog_version, table)
            }) {
                drop(fence);
                drop(version);
                drop(guard);
                drop(_run);
                drop(_rank);
                drop(gate);
                return Err(Error::SchemaChanged { table });
            }
            let direct_ok = self.commit.assigned_ts.load(Ordering::Acquire) == t0.get()
                && self.commit.visible_ts.load(Ordering::Acquire) == t0.get()
                && lsm.can_bulk_load()
                && (!has_live_subs || built.count <= MAX_DIRECT_PUBLISH_ROWS);

            let published_record = if direct_ok && has_live_subs {
                let mut mutations = Vec::with_capacity(
                    usize::try_from(built.count)
                        .unwrap_or(0)
                        .min(MAX_DIRECT_PUBLISH_ROWS as usize),
                );
                let mut seq = 0u64;
                crate::lsm::LsmAuthority::read_bulk_rows(
                    &version,
                    load_ts,
                    5_000,
                    self.blob_reader.as_ref(),
                    |batch| {
                        for row in batch {
                            mutations.push(rizzdb_log::RowMutation {
                                table,
                                row_id: rizzdb_core::RowId::new(seq),
                                op: rizzdb_log::MutationOp::Put(row),
                            });
                            seq += 1;
                        }
                        Ok(())
                    },
                )?;
                Some(rizzdb_log::Record::Commit(rizzdb_log::CommitRecord {
                    commit_ts: load_ts,
                    txn_id: bulk_txn_id,
                    catalog_version: snap.catalog_version,
                    mutations,
                }))
            } else {
                None
            };

            let installed = if direct_ok {
                let res = fence.install_manifest(
                    |manifest| {
                        let previous = manifest.current();
                        // Re-check every direct-install invariant under both `bulk_gate` and
                        // `manifest` (strictly ordered with `Checkpointer::hold`, commits, and
                        // other tables' `replay_from`, ADR-0040 / ADR-0051). Claim sequences
                        // `0..built.count` atomically before installing so no concurrent
                        // `Txn::insert` can collide.
                        let manifest_ready = previous.checkpoint_ts == t0
                            && previous.derived.is_empty()
                            && previous
                                .index_segments
                                .values()
                                .all(|e| e.table != table && e.replay_from == t0)
                            && !manifest.has_active_holds()
                            && !manifest.has_in_flight_wal_holds()
                            && previous
                                .tables
                                .iter()
                                .all(|(&id, comp)| id == table || comp.replay_from() == t0)
                            && lsm.try_claim_bulk_sequence(built.count);
                        if !manifest_ready {
                            return None;
                        }
                        let mut ops = vec![EditOp::Checkpoint {
                            checkpoint_ts: load_ts,
                            system,
                        }];
                        if !built.blobs.is_empty() {
                            ops.push(EditOp::AddBlobs {
                                blobs: built.blobs.clone(),
                            });
                        }
                        if previous.tables.contains_key(&table) {
                            let indexes = def
                                .primary_key_index
                                .into_iter()
                                .map(|pk_id| {
                                    (pk_id, rizzdb_log::manifest::IndexTreeState::Backfilled)
                                })
                                .collect();
                            ops.push(EditOp::Table {
                                table,
                                edit: ComponentEdit::AddL0Runs {
                                    runs: Vec::new(),
                                    indexes,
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
                            if let Some(pk_id) = def.primary_key_index {
                                ops.push(EditOp::Table {
                                    table,
                                    edit: ComponentEdit::ApplyLevelEdit {
                                        tree: rizzdb_log::manifest::LsmTreeKind::Index(pk_id),
                                        removed: Vec::new(),
                                        level: rizzdb_lsm::LEVELS - 1,
                                        added: built.keys.clone(),
                                    },
                                });
                            }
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
                        for &idx_id in previous.index_segments.keys() {
                            ops.push(EditOp::IndexSegments {
                                index: idx_id,
                                edit: rizzdb_log::manifest::IndexSegmentsEdit::RaiseReplayFrom {
                                    replay_from: load_ts,
                                },
                            });
                        }
                        Some(ManifestEdit::new(ops))
                    },
                    |manifest, outcome| {
                        guard.installed = true;
                        if !built.blobs.is_empty() {
                            self.blobs.record_manifested(built.blobs.iter().copied());
                        }
                        let q = manifest.retire_queue();
                        let mut rem = outcome.unreferenced;
                        for store in self.derived_stores() {
                            rem = store.defer_retire_owned(&q, rem);
                        }
                        if !rem.is_empty() {
                            q.retire_all(rem);
                        }
                        manifest.cleanup();
                        let snap = self.catalog_snapshot();
                        for (&other_id, t) in &snap.tables {
                            if other_id != table
                                && let Some(comp) = manifest.current().tables.get(&other_id)
                            {
                                t.durable.installed(comp);
                                t.durable.checkpoint_installed(load_ts);
                            }
                        }
                        for &idx_id in manifest.current().index_segments.keys() {
                            for store in self.derived_stores() {
                                store.note_replay_from_raised(idx_id, load_ts);
                            }
                        }
                        match manifest.current().tables.get(&table) {
                            Some(TableComponent::Lsm(e)) => e.clone(),
                            _ => entry.clone(),
                        }
                    },
                );
                match res {
                    Ok(installed_entry) => installed_entry,
                    Err(Error::CommitOutcomeUnknown) => {
                        // Ambiguous persistence: keep stranded files unretired (ADR-0051).
                        guard.installed = true;
                        return Err(Error::CommitOutcomeUnknown);
                    }
                    Err(e) => return Err(e),
                }
            } else {
                None
            };

            if let Some(installed_entry) = installed {
                fence.publish_bulk_load(
                    table,
                    load_ts,
                    built.count,
                    sys_next_txn_id,
                    published_record.as_ref(),
                    |wal_now| {
                        lsm.install_bulk_load(installed_entry, version, load_ts, wal_now);
                    },
                );
                return Ok(BulkLoadReport {
                    rows: usize::try_from(built.count).expect("row count fits usize"),
                    path: BulkLoadPath::DirectAtomic,
                });
            }
            // Fall through with `version` intact to replay the already-validated rows through
            // WAL-logged batched transactions (ADR-0051).
            version
        };

        // Direct install raced with a concurrent commit, backup hold, or sequence allocation:
        // under `DirectOnly`, fail atomically with zero rows committed; under `BestEffort`,
        // release the checkpoint lock, stream the staged runs into normal MVCC batches, then
        // retire the unused temporary files on drop of `guard`.
        drop(_run);
        drop(_rank);
        if mode == BulkLoadMode::DirectOnly {
            drop(installed_entry);
            drop(guard);
            drop(gate);
            return Err(Error::WriteConflict {
                table,
                target: rizzdb_core::ConflictTarget::Key(rizzdb_core::Key::from_bytes(&[])),
            });
        }
        let (loaded, path) = if mode == BulkLoadMode::Atomic {
            (
                self.bulk_load_single_txn_from_version(
                    table,
                    expected_catalog_version,
                    &installed_entry,
                    load_ts,
                    cancel,
                ),
                BulkLoadPath::SingleTxnAtomic,
            )
        } else {
            (
                self.bulk_load_batched_from_version(
                    table,
                    expected_catalog_version,
                    &installed_entry,
                    load_ts,
                    cancel,
                ),
                BulkLoadPath::BatchedNonAtomic,
            )
        };
        drop(installed_entry);
        drop(guard);
        drop(gate);
        loaded.map(|rows| BulkLoadReport { rows, path })
    }

    fn bulk_load_single_txn_from_version(
        &self,
        table: TableId,
        expected_catalog_version: Option<CatalogVersion>,
        version: &rizzdb_lsm::Version,
        load_ts: Timestamp,
        cancel: Option<&dyn Fn() -> Result<()>>,
    ) -> Result<usize> {
        const CHUNK: usize = 5_000;
        let mut tx = self.begin();
        if expected_catalog_version.is_some_and(|exp| !tx.table_schema_unchanged_since(table, exp))
        {
            return Err(Error::SchemaChanged { table });
        }
        let mut total = 0usize;
        crate::lsm::LsmAuthority::read_bulk_rows(
            version,
            load_ts,
            CHUNK,
            self.blob_reader.as_ref(),
            |batch| {
                for row in batch {
                    if total.is_multiple_of(1024)
                        && let Some(check) = cancel
                    {
                        check()?;
                    }
                    tx.insert(table, row)?;
                    total += 1;
                }
                Ok(())
            },
        )?;
        if let Some(check) = cancel {
            check()?;
        }
        if total > 0 {
            tx.commit()?;
        }
        Ok(total)
    }

    fn bulk_load_single_txn(
        &self,
        table: TableId,
        expected_catalog_version: Option<CatalogVersion>,
        cancel: Option<&dyn Fn() -> Result<()>>,
        rows: impl IntoIterator<Item = Result<rizzdb_core::Row>>,
    ) -> Result<usize> {
        let mut tx = self.begin();
        if expected_catalog_version.is_some_and(|exp| !tx.table_schema_unchanged_since(table, exp))
        {
            return Err(Error::SchemaChanged { table });
        }
        let mut total = 0usize;
        for row in rows {
            if total.is_multiple_of(1024)
                && let Some(check) = cancel
            {
                check()?;
            }
            tx.insert(table, row?)?;
            total += 1;
        }
        if let Some(check) = cancel {
            check()?;
        }
        if total > 0 {
            tx.commit()?;
        }
        Ok(total)
    }

    fn bulk_load_batched_from_version(
        &self,
        table: TableId,
        expected_catalog_version: Option<CatalogVersion>,
        version: &rizzdb_lsm::Version,
        load_ts: Timestamp,
        cancel: Option<&dyn Fn() -> Result<()>>,
    ) -> Result<usize> {
        const BATCH: usize = 5_000;
        let mut total = 0usize;
        crate::lsm::LsmAuthority::read_bulk_rows(
            version,
            load_ts,
            BATCH,
            self.blob_reader.as_ref(),
            |batch| {
                if let Some(check) = cancel {
                    check()?;
                }
                let n = batch.len();
                let mut tx = self.begin();
                if expected_catalog_version
                    .is_some_and(|exp| !tx.table_schema_unchanged_since(table, exp))
                {
                    return Err(Error::SchemaChanged { table });
                }
                for (i, row) in batch.into_iter().enumerate() {
                    if i.is_multiple_of(1024)
                        && let Some(check) = cancel
                    {
                        check()?;
                    }
                    tx.insert(table, row)?;
                }
                tx.commit()?;
                total += n;
                Ok(())
            },
        )?;
        Ok(total)
    }

    fn bulk_load_batched(
        &self,
        table: TableId,
        expected_catalog_version: Option<CatalogVersion>,
        cancel: Option<&dyn Fn() -> Result<()>>,
        rows: impl IntoIterator<Item = Result<rizzdb_core::Row>>,
    ) -> Result<usize> {
        const BATCH: usize = 5_000;
        let mut iter = rows.into_iter().peekable();
        let mut total = 0usize;
        while iter.peek().is_some() {
            if let Some(check) = cancel {
                check()?;
            }
            let mut tx = self.begin();
            if expected_catalog_version
                .is_some_and(|exp| !tx.table_schema_unchanged_since(table, exp))
            {
                return Err(Error::SchemaChanged { table });
            }
            let mut in_batch = 0usize;
            while in_batch < BATCH
                && let Some(row) = iter.next()
            {
                if in_batch.is_multiple_of(1024)
                    && let Some(check) = cancel
                {
                    check()?;
                }
                tx.insert(table, row?)?;
                in_batch += 1;
            }
            tx.commit()?;
            total += in_batch;
        }
        Ok(total)
    }
}
