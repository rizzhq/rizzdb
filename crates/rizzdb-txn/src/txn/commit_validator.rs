//! Unified MVCC commit-time conflict validation and recording (`ADR-0017`, `ADR-0020`, `ADR-0060`).
//!
//! Single authority shared by unspilled DML commits (`txn/commit.rs`), chunked DML commits
//! (`txn/commit_chunked.rs`), and transactional DDL + mixed DDL/DML commits (`txn/ddl/commit.rs`).

use std::collections::BTreeSet;

use rizzdb_core::{
    CatalogVersion, ConflictTarget, Error, IndexId, Key, Result, RowId, TableId, Timestamp,
};
use rizzdb_log::CatalogConflictContract;

use super::ddl::StagedCatalog;
use super::{Txn, WriteOp};
use crate::catalog::{CatalogSnapshot, CommittedTableId};

/// Single commit-time validation authority for DML schema/constraint fences and staged DDL FCW
/// contracts (`ADR-0017`, `ADR-0020`, `ADR-0060`).
pub(crate) struct CommitValidator;

impl CommitValidator {
    /// Validates latest-catalog invariants for all written tables (including delete-only tables)
    /// and referenced FK parent tables inside a `CommitSection`.
    ///
    /// Enforces:
    /// 1. Every written table (including delete-only) still exists at `latest`.
    /// 2. Every table with puts (`Insert`/`Update`/`Patch`) has `shape_version <= snapshot_ver`
    ///    (`ADR-0020`, puts-only physical slot-count fence).
    /// 3. Every written table (**including `WriteOp::Delete`**) has
    ///    `table_dml_fence_version(latest, t) <= snapshot_ver` (`AddCheck`, `AddForeignKey` on
    ///    child & parent, `CreateTable*` with FK on parent, `ValidateConstraint` on table & any
    ///    FK parent).
    /// 4. Every written table has unchanged `index_version` between `snapshot_ver` and `latest`.
    /// 5. Every FK parent `(t, index)` in `key_refs` / `key_ref_overflow` still exists at `latest`
    ///    and, if non-PK, has unchanged `index_version`.
    /// 6. No written table currently has a concurrent `staged_unique_building` index.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn validate_dml_table_fences(
        store: &CatalogSnapshot,
        latest: CatalogVersion,
        snapshot_ver: CatalogVersion,
        written_tables: &BTreeSet<TableId>,
        put_tables: &BTreeSet<TableId>,
        staged_unique_building: &rizzdb_core::FxMap<TableId, rizzdb_core::FxSet<IndexId>>,
        key_refs: &BTreeSet<(TableId, IndexId, Key)>,
        key_ref_overflow: &BTreeSet<(TableId, IndexId)>,
    ) -> Result<()> {
        if latest != snapshot_ver {
            // 1. Every written table (including delete-only) must still exist.
            for &t in written_tables {
                let _ = store.catalog.table_def(latest, t)?;
            }
            // 2. Puts must match the table's physical shape version (`ADR-0020`).
            for &t in put_tables {
                let def = store.catalog.table_def(latest, t)?;
                if def.evolution.shape_version > snapshot_ver.get() {
                    return Err(Error::SchemaChanged { table: t });
                }
            }
            // 3. Constraint/FK DML fences apply to ALL written tables including `WriteOp::Delete`.
            for &t in written_tables {
                if store.catalog.table_dml_fence_version(latest, t) > snapshot_ver {
                    return Err(Error::SchemaChanged { table: t });
                }
            }
            // 4. Index lifecycle changes fence all writes (deletes included; `ADR-0029` dec. 5).
            for &t in written_tables {
                if store.catalog.index_version(latest, t)
                    != store.catalog.index_version(snapshot_ver, t)
                {
                    return Err(Error::SchemaChanged { table: t });
                }
            }
            // 5. Referenced FK parent tables must remain live and keep their referenced unique
            //    index version (catching concurrent DROP TABLE, TRUNCATE, table rewrite, or
            //    DROP INDEX of a referenced unique index).
            for (t, index) in key_refs
                .iter()
                .map(|(t, idx, _)| (*t, *idx))
                .chain(key_ref_overflow.iter().copied())
            {
                let def = store.catalog.table_def(latest, t)?;
                if def.primary_key_index != Some(index)
                    && store.catalog.index_version(latest, t)
                        != store.catalog.index_version(snapshot_ver, t)
                {
                    return Err(Error::SchemaChanged { table: t });
                }
            }
        }
        // 6. Concurrent staged unique index build on any written table forces retry.
        if !staged_unique_building.is_empty() {
            for &t in written_tables {
                if staged_unique_building.contains_key(&t) {
                    return Err(Error::SchemaChanged { table: t });
                }
            }
        }
        Ok(())
    }

    /// Validates all staged DDL operations against concurrent DML mutations, bulk loads, and FK
    /// child `key_refs` after `read_ts`, driven by the exhaustive [`CatalogChange::conflict_contract`]
    /// classifier (`ADR-0017`, `ADR-0060`).
    ///
    /// Returns the deduplicated list of tables that must receive a `DmlFenceEntry` at the new
    /// catalog version so concurrent DML transactions with snapshots predating this DDL abort
    /// with `SchemaChanged`.
    pub(crate) fn validate_staged_ddl(
        staged: &StagedCatalog,
        section: &crate::CommitGuard<'_>,
        latest_ver: CatalogVersion,
        read_ts: Timestamp,
    ) -> Result<Vec<TableId>> {
        let mut contract = CatalogConflictContract::default();
        for op in &staged.ops {
            let c = op.conflict_contract();
            contract.fences_dml_on.extend(c.fences_dml_on);
            contract.requires_unmutated.extend(c.requires_unmutated);
            contract
                .requires_no_index_refs
                .extend(c.requires_no_index_refs);
            contract
                .validates_constraints
                .extend(c.validates_constraints);
        }

        // Include every external FK parent captured at the exact step each `VALIDATE CONSTRAINT`
        // ran (immune to subsequent `RENAME CONSTRAINT` / `RENAME TABLE` / `RENAME COLUMN` in the
        // same transaction).
        for &parent in &staged.validated_fk_parents {
            contract.requires_unmutated.push(parent);
            contract.fences_dml_on.push(parent);
        }

        // Also resolve `VALIDATE CONSTRAINT name` against the overlay/committed catalog as a
        // fallback for callers that construct `StagedCatalog` ops directly.
        for (table, constraint_name) in &contract.validates_constraints {
            let def = staged
                .overlay
                .catalog
                .table_def(staged.version, *table)
                .or_else(|_| section.catalog.catalog.table_def(latest_ver, *table));
            if let Ok(def) = def {
                for fk in &def.constraints.foreign_keys {
                    if def
                        .effective_fk_name(fk)
                        .eq_ignore_ascii_case(constraint_name)
                        && fk.parent_table != *table
                        && fk.parent_table != rizzdb_core::ForeignKeyConstraint::SELF_TABLE_SENTINEL
                    {
                        contract.requires_unmutated.push(fk.parent_table);
                        contract.fences_dml_on.push(fk.parent_table);
                    }
                }
            }
        }

        // Check every existing table requiring no concurrent DML mutation or bulk load since
        // `read_ts` (includes `unique_index_tables`, `DropTable`, `TRUNCATE`, table rewrites,
        // `NOT NULL` column without default, validated `ADD CHECK`, validated `ADD FOREIGN KEY`
        // child & parent, and `VALIDATE CONSTRAINT` table & FK parent).
        let mut checked_unmutated: BTreeSet<TableId> = BTreeSet::new();
        for &t in staged
            .unique_index_tables
            .iter()
            .chain(contract.requires_unmutated.iter())
        {
            if staged.created_tables.contains(&t) || !checked_unmutated.insert(t) {
                continue;
            }
            let ct = CommittedTableId::assert_committed(t);
            if section.catalog.last_mutation(t) > read_ts
                || section.conflicts.table_bulk_loaded_after(ct, read_ts)
            {
                return Err(Error::WriteConflict {
                    table: t,
                    target: ConflictTarget::Row(RowId::new(0)),
                });
            }
        }

        // Check every existing dropped/truncated/rewritten table against concurrent FK child
        // `key_refs` committed after `read_ts` (`O(1)` via `ConflictTable::last_index_ref_ts`).
        let mut checked_no_refs: BTreeSet<TableId> = BTreeSet::new();
        for &t in &contract.requires_no_index_refs {
            if staged.created_tables.contains(&t) || !checked_no_refs.insert(t) {
                continue;
            }
            let ct = CommittedTableId::assert_committed(t);
            if section.conflicts.any_index_referenced_after(ct, read_ts) {
                return Err(Error::WriteConflict {
                    table: t,
                    target: ConflictTarget::Row(RowId::new(0)),
                });
            }
        }

        let mut fence_tables: Vec<TableId> = Vec::new();
        let mut seen_fence: BTreeSet<TableId> = BTreeSet::new();
        for t in contract.fences_dml_on {
            if seen_fence.insert(t) {
                fence_tables.push(t);
            }
        }
        Ok(fence_tables)
    }
}

impl<'e> Txn<'e> {
    /// The first conflict of the write set against the recent-change table: row conflicts of
    /// updates and deletes in write-set order, then key conflicts of inserts in key order (as
    /// in P0). `keys[i]` is the key of the `i`-th write (`None` for a keyless table).
    pub(super) fn find_conflict(
        &self,
        conflicts: &crate::conflict::ConflictTable,
        keys: &[Option<Key>],
        read_ts: Timestamp,
    ) -> Option<(TableId, ConflictTarget)> {
        let writes = self.state.overlay.unspilled_writes();
        for ((t, id), op) in writes {
            let rewrites = op.rewrites();
            if rewrites
                && conflicts.row_changed_after(CommittedTableId::assert_committed(*t), *id, read_ts)
            {
                return Some((*t, ConflictTarget::Row(*id)));
            }
        }
        let inserted: BTreeSet<(TableId, &Key)> = writes
            .iter()
            .zip(keys)
            .filter_map(|(((t, _), op), key)| {
                matches!(op, WriteOp::Insert(_))
                    .then(|| key.as_ref().map(|k| (*t, k)))
                    .flatten()
            })
            .collect();
        inserted
            .into_iter()
            .find(|(t, key)| {
                self.def_of(*t)
                    .ok()
                    .and_then(|d| d.primary_key_index)
                    .is_some_and(|pk_id| {
                        conflicts.index_changed_after(
                            CommittedTableId::assert_committed(*t),
                            pk_id,
                            key,
                            read_ts,
                        )
                    })
            })
            .map(|(t, key)| (t, ConflictTarget::Key(key.clone())))
    }

    #[inline]
    pub(super) fn is_pk_index(&self, table: TableId, index: IndexId) -> bool {
        self.def_of(table).ok().and_then(|d| d.primary_key_index) == Some(index)
    }

    /// Whether this transaction holds any cross-table FK key-existence references.
    #[inline]
    pub(super) fn has_key_refs(&self) -> bool {
        !self.state.key_refs.is_empty() || !self.state.key_ref_overflow.is_empty()
    }

    /// Validates secondary unique-index writes (`ADR-0029` decision 4) and symmetric parent/child
    /// key-existence references (`ADR-0017`, `ADR-0090`) against `conflicts` after `read_ts`,
    /// also confirming that every non-newly-created parent table in `key_refs` / `key_ref_overflow`
    /// is still live at `latest_ver`.
    pub(super) fn validate_index_and_key_ref_conflicts(
        &self,
        conflicts: &crate::conflict::ConflictTable,
        latest_catalog: &CatalogSnapshot,
        latest_ver: CatalogVersion,
        created_tables: &BTreeSet<TableId>,
        tuples: &rizzdb_index::ordered::WriteIndexes,
    ) -> Result<()> {
        if let Some(t) = tuples.taken.iter().find(|t| {
            !self.is_pk_index(t.table, t.index)
                && !created_tables.contains(&t.table)
                && conflicts.index_changed_after(
                    CommittedTableId::assert_committed(t.table),
                    t.index,
                    &t.prefix,
                    self.snapshot.read_ts,
                )
        }) {
            return Err(Error::WriteConflict {
                table: t.table,
                target: ConflictTarget::IndexKey {
                    index: t.index,
                    key: Box::new(t.prefix.clone()),
                },
            });
        }
        // 1. Child side: any referenced parent key freed after `read_ts` or dropped parent table
        //    aborts this commit.
        for (table, index, key) in &self.state.key_refs {
            if created_tables.contains(table) {
                continue;
            }
            if latest_catalog.catalog.table_dropped(latest_ver, *table) {
                return Err(Error::UnknownTable { table: *table });
            }
            if conflicts.index_freed_after(
                CommittedTableId::assert_committed(*table),
                *index,
                key,
                self.snapshot.read_ts,
            ) {
                let target = if self.is_pk_index(*table, *index) {
                    ConflictTarget::Key(key.clone())
                } else {
                    ConflictTarget::IndexKey {
                        index: *index,
                        key: Box::new(key.clone()),
                    }
                };
                return Err(Error::WriteConflict {
                    table: *table,
                    target,
                });
            }
        }
        for &(table, index) in &self.state.key_ref_overflow {
            if created_tables.contains(&table) {
                continue;
            }
            if latest_catalog.catalog.table_dropped(latest_ver, table) {
                return Err(Error::UnknownTable { table });
            }
            if conflicts.any_index_freed_after(
                CommittedTableId::assert_committed(table),
                index,
                self.snapshot.read_ts,
            ) {
                return Err(Error::WriteConflict {
                    table,
                    target: ConflictTarget::Row(RowId::new(0)),
                });
            }
        }
        // 2. Parent side: deleting a primary key or freeing a unique-index tuple conflicts if a
        //    concurrent commit asserted existence of that key after `read_ts`.
        for (t, index, key) in &tuples.freed {
            if created_tables.contains(t) {
                continue;
            }
            if conflicts.index_referenced_after(
                CommittedTableId::assert_committed(*t),
                *index,
                key,
                self.snapshot.read_ts,
            ) {
                let target = if self.is_pk_index(*t, *index) {
                    ConflictTarget::Key(key.clone())
                } else {
                    ConflictTarget::IndexKey {
                        index: *index,
                        key: Box::new(key.clone()),
                    }
                };
                return Err(Error::WriteConflict { table: *t, target });
            }
        }
        Ok(())
    }

    /// Validates buffered row, primary-key, secondary unique-index, and `key_refs` conflicts
    /// against `conflicts` after `read_ts` (shared by `commit_with_ddl`).
    pub(super) fn validate_dml_conflicts(
        &self,
        conflicts: &crate::conflict::ConflictTable,
        latest_catalog: &CatalogSnapshot,
        latest_ver: CatalogVersion,
        created_tables: &BTreeSet<TableId>,
        keys: &[Option<Key>],
        tuples: &rizzdb_index::ordered::WriteIndexes,
    ) -> Result<()> {
        if !keys.is_empty()
            && let Some((table, target)) =
                self.find_conflict(conflicts, keys, self.snapshot.read_ts)
        {
            return Err(Error::WriteConflict { table, target });
        }
        self.validate_index_and_key_ref_conflicts(
            conflicts,
            latest_catalog,
            latest_ver,
            created_tables,
            tuples,
        )
    }

    /// Records a sequenced commit's written rows, unique-index tuples, key references, and any
    /// overflow markers into `section.conflicts` and updates the conflict-table byte counter.
    pub(super) fn record_commit_conflicts(
        &self,
        section: &mut crate::CommitGuard<'_>,
        commit_ts: Timestamp,
        tuples: rizzdb_index::ordered::WriteIndexes,
    ) {
        section.conflicts.record_with_refs(
            commit_ts,
            self.state
                .overlay
                .unspilled_writes()
                .keys()
                .map(|&(t, r)| (CommittedTableId::assert_committed(t), r)),
            tuples.taken.into_iter().map(|t| {
                (
                    CommittedTableId::assert_committed(t.table),
                    t.index,
                    t.prefix,
                )
            }),
            tuples
                .freed
                .into_iter()
                .map(|(t, idx, k)| (CommittedTableId::assert_committed(t), idx, k)),
            self.state
                .key_refs
                .iter()
                .map(|(t, idx, k)| (CommittedTableId::assert_committed(*t), *idx, k.clone())),
        );
        if !self.state.key_ref_overflow.is_empty() {
            let mut overflow = crate::conflict::ChunkedCommitConflict::new(commit_ts);
            for &(t, idx) in &self.state.key_ref_overflow {
                overflow
                    .ref_indexes
                    .insert((CommittedTableId::assert_committed(t), idx));
            }
            overflow.finalize_bytes();
            section.conflicts.record_chunked(overflow);
        }
        self.engine
            .lsm_env
            .counters
            .set_conflict_bytes(section.conflicts.heap_bytes());
    }
}

/// Computes the `ConflictTable::prune` budget for a commit recording `recorded` entries, scaling
/// up when `ConflictTable` memory exceeds half (4×) or all (16×) of the `ResidentMeta` share.
///
/// Under `ResidentMeta` / `ConflictTable` pressure (for example between background GC ticks or
/// under `Maintenance::Manual`), also refreshes `conflict_horizon` with an O(1) non-expiring
/// peek of the oldest active read-write snapshot pin so aggressive pruning actually reclaims
/// obsolete entries rather than spinning against a stale horizon.
pub(super) fn pressure_scaled_prune_budget(engine: &crate::EngineInner, recorded: usize) -> usize {
    let base_batch = engine.config.test_conflict_prune_batch();
    let resident_share = engine
        .lsm_env
        .memory
        .share(rizzdb_core::MemoryClass::ResidentMeta);
    let conflict_bytes = engine.lsm_env.counters.conflict_bytes();
    let over_half = conflict_bytes > resident_share / 2
        || engine
            .lsm_env
            .memory
            .is_over_share(rizzdb_core::MemoryClass::ResidentMeta);
    if over_half && conflict_bytes > 0 {
        let conflict = engine
            .snapshots
            .registry
            .current_horizons(&engine.commit.visible_ts)
            .conflict;
        engine
            .snapshots
            .conflict_horizon
            .fetch_max(conflict.get(), std::sync::atomic::Ordering::Release);
    }
    let batch = if conflict_bytes > resident_share {
        base_batch.saturating_mul(16)
    } else if over_half {
        base_batch.saturating_mul(4)
    } else {
        base_batch
    };
    crate::conflict::ConflictTable::prune_budget(batch, recorded)
}
