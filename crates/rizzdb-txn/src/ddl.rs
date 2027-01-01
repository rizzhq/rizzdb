//! DDL: autocommit wrappers over the unified transactional DDL engine (`txn/ddl.rs`, `ADR-0060`)
//! plus engine-level index-build lifecycle transitions and dropped-table reclamation.

use rizzdb_core::{
    BitmapColumn, ColumnDef, ColumnId, Error, IndexDef, IndexId, IndexKind, Result, TableDef,
    TableDefInput, TableId, Timestamp, Value,
};
use rizzdb_log::{CatalogChange, CatalogRecord, Record};

use crate::EngineInner;
use crate::catalog::{CatalogSnapshot, IndexEntry};
use crate::commit_fence::CommitFence;
use rizzdb_sync::sync::{Arc, Ordering};

impl EngineInner {
    /// Publishes a DDL commit in its drained section: the next snapshot is the section's with
    /// `change` applied (catalog vectors cloned, every `Arc<Table>` shared); the section's
    /// copy and the cell take it; `before_publish` runs (`schema_changed`, representation
    /// maps, the commit stream); then `visible_ts` is published. Returns the previous
    /// snapshot: the caller drops it after the section.
    #[must_use]
    pub(crate) fn publish_ddl(
        &self,
        section: &mut crate::CommitGuard<'_>,
        commit_ts: Timestamp,
        change: impl FnOnce(&mut CatalogSnapshot),
        before_publish: impl FnOnce(&mut crate::CommitGuard<'_>),
    ) -> Arc<CatalogSnapshot> {
        let mut next = (*section.catalog).clone();
        change(&mut next);
        let previous =
            crate::catalog::swap_for_ddl(&self.locks, &self.catalog, &mut section.catalog, next);
        before_publish(section);
        self.commit
            .visible_ts
            .store(commit_ts.get(), Ordering::Release);
        previous
    }

    /// Enters the drained DDL commit section via [`CommitFence::enter_ddl`], rejecting poisoned or
    /// closed engines inside the section so no DDL record can append to a sealed WAL (`docs/internals/mvcc-and-transactions.md`).
    pub(crate) fn ddl_section(&self) -> Result<crate::CommitGuard<'_>> {
        CommitFence::enter_ddl(self)
    }

    /// Appends a DDL record durably in a drained section via [`CommitFence::durable_commit`],
    /// advancing durable watermarks on success and poisoning on ambiguous sync (`ADR-0003`).
    pub(crate) fn ddl_append(
        &self,
        section: &mut crate::CommitGuard<'_>,
        record: &Record,
        what: &str,
    ) -> Result<()> {
        CommitFence::durable_commit(self, section, record, what)
    }

    /// Atomically advances or updates a committed sequence outside the caller's transaction
    /// (PostgreSQL non-transactional `nextval` / `setval` semantics) and appends the new
    /// sequence state durably to the WAL.
    pub(crate) fn mutate_sequence_durable(
        &self,
        name: &rizzdb_core::ObjectName,
        mutate: impl FnOnce(&mut rizzdb_core::SequenceDef) -> Result<i64>,
    ) -> Result<i64> {
        let mut section = self.ddl_section()?;
        let latest_ver = section.catalog.catalog.latest_catalog_version();
        let current = section
            .catalog
            .catalog
            .sequence_by_name(latest_ver, name)
            .ok_or_else(|| Error::UnknownTableName {
                name: name.display_sql(),
            })?;
        let mut updated = (**current).clone();
        let value = mutate(&mut updated)?;
        let commit_ts = section.durable.meta().visible_ts.next();
        let cat_version = latest_ver.next();
        let record = Record::Catalog(CatalogRecord {
            commit_ts,
            catalog_version: cat_version,
            change: CatalogChange::AlterSequence(updated.clone()),
        });
        self.ddl_append(&mut section, &record, "sequence advance")?;
        let seq_id = updated.id;
        let key = updated.name.clone();
        let def = std::sync::Arc::new(updated);
        let prev = {
            let _poison = self.poison_on_unwind();
            self.publish_ddl(
                &mut section,
                commit_ts,
                |next| {
                    next.catalog.add_sequence(crate::catalog::SequenceEntry {
                        commit_ts,
                        version: cat_version,
                        id: seq_id,
                        key,
                        def: Some(def),
                        value_only: true,
                    });
                },
                |s| {
                    s.push_history(&record);
                    s.publish(&record, &[]);
                },
            )
        };
        drop(section);
        drop(prev);
        Ok(value)
    }

    /// Executes a synchronous autocommit DDL operation through the unified transactional DDL
    /// engine (`txn/ddl.rs`, `ADR-0060`), retrying transparently if a concurrent DDL advanced
    /// `catalog_version` or GC moved the snapshot horizon between `Txn::begin` and
    /// `CommitFence::enter_ddl`.
    fn run_autocommit_ddl<T>(
        &self,
        mut stage: impl FnMut(&mut crate::Txn<'_>) -> Result<Option<T>>,
    ) -> Result<Option<(T, Timestamp)>> {
        const MAX_SNAPSHOT_RETRIES: usize = 8;
        let mut snapshot_retries = 0usize;
        loop {
            self.close.check_live()?;
            let mut tx = self.begin();
            let val = match stage(&mut tx) {
                Ok(Some(v)) => v,
                Ok(None) => return Ok(None),
                Err(e @ Error::SnapshotTooOld { .. }) => {
                    snapshot_retries += 1;
                    if snapshot_retries > MAX_SNAPSHOT_RETRIES {
                        return Err(e);
                    }
                    continue;
                }
                Err(e) => return Err(e),
            };
            match tx.commit() {
                Ok(Some(ts)) => return Ok(Some((val, ts))),
                Ok(None) => return Ok(None),
                Err(Error::WriteConflict { .. }) => continue,
                Err(e @ Error::SnapshotTooOld { .. }) => {
                    snapshot_retries += 1;
                    if snapshot_retries > MAX_SNAPSHOT_RETRIES {
                        return Err(e);
                    }
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Creates a table (auto-commit DDL).
    pub fn create_table(&self, input: TableDefInput) -> Result<(TableId, Timestamp)> {
        self.create_table_with_storage(input, None)
    }

    /// Creates a table with an optional explicit [`rizzdb_core::TableStorage`] override
    /// (`CREATE TABLE ... WITH (storage = 'column' | 'row')`).
    pub fn create_table_with_storage(
        &self,
        input: TableDefInput,
        storage_override: Option<rizzdb_core::TableStorage>,
    ) -> Result<(TableId, Timestamp)> {
        self.create_table_with_options(
            input,
            storage_override,
            rizzdb_core::TableConstraints::default(),
        )
    }

    /// Creates a table with an optional explicit [`rizzdb_core::TableStorage`] override and
    /// persisted SQL [`rizzdb_core::TableConstraints`] (`DEFAULT` expressions and `CHECK`
    /// constraints; docs/internals/mvcc-and-transactions.md).
    pub fn create_table_with_options(
        &self,
        input: TableDefInput,
        storage_override: Option<rizzdb_core::TableStorage>,
        constraints: rizzdb_core::TableConstraints,
    ) -> Result<(TableId, Timestamp)> {
        self.create_table_with_unique_indexes(
            input,
            storage_override,
            constraints,
            Vec::new(),
            false,
        )
        .map(|opt| opt.expect("if_not_exists == false always creates or errors"))
    }

    /// Creates a table together with zero or more initially-ready unique ordered indexes in a
    /// single drained `CommitSection`, single WAL record (`CatalogChange::CreateTable` when
    /// `unique_indexes` is empty, `CatalogChange::CreateTableWithIndexes` otherwise, docs/internals/mvcc-and-transactions.md
    /// amendment), single fsync, and single `catalog.swap`.
    ///
    /// # Errors
    ///
    /// `TableExists` (table name taken when `!if_not_exists`, or any unique index name collides
    /// with a live index or another constraint in the same statement), `InvalidSchema`,
    /// `UnknownTable` (missing external FK parent), `Unsupported`, `Poisoned`,
    /// `CommitOutcomeUnknown`.
    pub fn create_table_with_unique_indexes(
        &self,
        input: TableDefInput,
        storage_override: Option<rizzdb_core::TableStorage>,
        constraints: rizzdb_core::TableConstraints,
        unique_indexes: Vec<(String, Vec<ColumnId>)>,
        if_not_exists: bool,
    ) -> Result<Option<(TableId, Timestamp)>> {
        self.run_autocommit_ddl(|tx| {
            let opt = tx.create_table_with_unique_indexes(
                input.clone(),
                storage_override,
                constraints.clone(),
                unique_indexes.clone(),
                if_not_exists,
            )?;
            Ok(opt.map(|id| tx.resolve_committed_table_id(id)))
        })
    }

    /// Adds a column with a default (auto-commit DDL, ADR-0020): rows stored before read
    /// `default` in it. Returns the new slot and the commit timestamp.
    ///
    /// # Errors
    ///
    /// `InvalidSchema` (name empty or taken among live columns, a default of another type or
    /// `Null` for a NOT NULL column), `UnknownTable`, `Poisoned`, `CommitOutcomeUnknown`.
    pub fn add_column(
        &self,
        table: TableId,
        column: ColumnDef,
        default: Value,
    ) -> Result<(ColumnId, Timestamp)> {
        self.add_column_with_bound(table, column, default, None)
    }

    /// Adds a column to `table` with an optional persisted [`rizzdb_core::ColumnTypeBound`]
    /// (`SMALLINT`, `INT`, `VARCHAR(n)`, `CHAR(n)`; `docs/internals/mvcc-and-transactions.md` amendment).
    pub fn add_column_with_bound(
        &self,
        table: TableId,
        column: ColumnDef,
        default: Value,
        type_bound: Option<rizzdb_core::ColumnTypeBound>,
    ) -> Result<(ColumnId, Timestamp)> {
        self.run_autocommit_ddl(|tx| {
            tx.add_column_with_bound(table, column.clone(), default.clone(), type_bound)
                .map(Some)
        })
        .map(|opt| opt.expect("add_column always commits or errors"))
    }

    /// Renames a live column (auto-commit DDL; running writers are not affected).
    ///
    /// # Errors
    ///
    /// As [`Self::add_column`]; `InvalidSchema` for a dropped or unknown slot.
    pub fn rename_column(&self, table: TableId, column: ColumnId, name: &str) -> Result<Timestamp> {
        self.run_autocommit_ddl(|tx| tx.rename_column(table, column, name).map(|()| Some(())))
            .map(|opt| opt.expect("rename_column always commits or errors").1)
    }

    /// Drops a live column other than the primary key (auto-commit DDL): it reads `Null` and
    /// leaves names and `SELECT *` from the commit on; LSM compactions remove its data once no
    /// older snapshot can read it.
    ///
    /// # Errors
    ///
    /// As [`Self::rename_column`]; `ColumnInUse` if an index references it.
    pub fn drop_column(&self, table: TableId, column: ColumnId) -> Result<Timestamp> {
        self.run_autocommit_ddl(|tx| tx.drop_column(table, column).map(|()| Some(())))
            .map(|opt| opt.expect("drop_column always commits or errors").1)
    }

    /// Creates a bitmap index on one column (auto-commit DDL, ADR-0008/docs/internals/mvcc-and-transactions.md): one unbanded
    /// position.
    pub fn create_index(
        &self,
        name: &str,
        table: TableId,
        column: ColumnId,
    ) -> Result<(IndexId, Timestamp)> {
        self.create_bitmap_index(name, table, &[BitmapColumn::plain(column)])
    }

    /// Creates a bitmap index over `columns` (its positions, docs/internals/indexes-and-segments.md), banded or not.
    ///
    /// # Errors
    ///
    /// `InvalidSchema` (the index rules), `TableExists` for a taken name, `UnknownTable`,
    /// `Poisoned`, `CommitOutcomeUnknown`.
    pub fn create_bitmap_index(
        &self,
        name: &str,
        table: TableId,
        columns: &[BitmapColumn],
    ) -> Result<(IndexId, Timestamp)> {
        self.run_autocommit_ddl(|tx| {
            let opt = tx.create_index_def(
                name,
                table,
                IndexKind::Bitmap {
                    columns: columns.to_vec(),
                },
                false,
            )?;
            Ok(opt.map(|id| tx.resolve_committed_index_id(id)))
        })
        .map(|opt| opt.expect("create_bitmap_index always commits or errors"))
    }

    /// Creates ordered index `name` on `columns` of `table` (docs/internals/indexes-and-segments.md decisions 1–2) and
    /// returns its id and `T0` without waiting for the build. In one drained section it
    /// attaches the index to the table's storage (`ApplySink::index_added`, which refuses a
    /// storage without ordered indexes before anything is written) and commits `CreateIndex`
    /// at `T0`; every later commit of the table writes its entries. The backfill runs as
    /// maintenance (`crate::build`); [`EngineInner::wait_index_ready`] waits for `IndexReady`.
    ///
    /// # Errors
    ///
    /// `InvalidSchema` (the index rules), `TableExists` for a taken name, `UnknownTable`,
    /// `Unsupported` for a storage without ordered indexes, `Poisoned`,
    /// `CommitOutcomeUnknown`.
    pub fn create_ordered_index(
        &self,
        name: &str,
        table: TableId,
        columns: Vec<ColumnId>,
        unique: bool,
    ) -> Result<(IndexId, Timestamp)> {
        let desc = vec![false; columns.len()];
        self.create_ordered_index_with_desc(name, table, columns, desc, unique)
    }

    /// Creates ordered index `name` on `columns` of `table` and waits deterministically up to
    /// `timeout` until `IndexReady` is visible (`visible_ts >= ready_ts`), returning
    /// `(index_id, ready_ts)`.
    ///
    /// Prefer this over [`Self::create_ordered_index`] whenever the caller expects subsequent
    /// snapshots to read through the index immediately.
    ///
    /// # Errors
    ///
    /// Returns any error from [`Self::create_ordered_index`] or [`Self::wait_index_ready`].
    pub fn create_ordered_index_ready(
        &self,
        name: &str,
        table: TableId,
        columns: Vec<ColumnId>,
        unique: bool,
        timeout: std::time::Duration,
    ) -> Result<(IndexId, Timestamp)> {
        let (idx, _) = self.create_ordered_index(name, table, columns, unique)?;
        let ready_ts = self.wait_index_ready(idx, timeout)?;
        Ok((idx, ready_ts))
    }

    /// Creates an ordered secondary index with explicit per-column `DESC` flags
    /// (`desc.len() == columns.len()`, `true` = descending).
    ///
    /// # Errors
    ///
    /// As [`Self::create_ordered_index`].
    pub fn create_ordered_index_with_desc(
        &self,
        name: &str,
        table: TableId,
        columns: Vec<ColumnId>,
        desc: Vec<bool>,
        unique: bool,
    ) -> Result<(IndexId, Timestamp)> {
        let keys = columns
            .into_iter()
            .map(rizzdb_core::IndexKey::Column)
            .collect();
        self.create_ordered_index_full(name, table, keys, desc, unique, None)
    }

    /// Creates an ordered secondary index supporting expression keys and/or a partial `WHERE`
    /// predicate (`docs/internals/indexes-and-segments.md`).
    ///
    /// # Errors
    ///
    /// As [`Self::create_ordered_index`].
    pub fn create_ordered_index_full(
        &self,
        name: &str,
        table: TableId,
        keys: Vec<rizzdb_core::IndexKey>,
        desc: Vec<bool>,
        unique: bool,
        predicate: Option<rizzdb_core::IndexExpr>,
    ) -> Result<(IndexId, Timestamp)> {
        let (def, table_def, commit_ts) =
            self.ordered_index_section(name, table, keys, desc, unique, predicate, false)?;
        self.register_build(&def, &table_def, commit_ts);
        Ok((def.id, commit_ts))
    }

    /// Creates an ordered index on an **empty** table (no row sequence ever allocated), marking
    /// it `Ready` synchronously before returning so callers such as `CREATE TABLE (... UNIQUE ...)`
    /// do not race with a background `IndexReady` catalog-version bump on immediate DML.
    ///
    /// # Errors
    ///
    /// `InvalidSchema` (index rules or non-empty table), `TableExists` for a taken name,
    /// `UnknownTable`, `Unsupported` for a storage without ordered indexes, `Poisoned`,
    /// `CommitOutcomeUnknown`.
    pub fn create_ordered_index_on_empty_table(
        &self,
        name: &str,
        table: TableId,
        columns: Vec<ColumnId>,
        desc: Vec<bool>,
        unique: bool,
    ) -> Result<(IndexId, Timestamp)> {
        let keys = columns
            .into_iter()
            .map(rizzdb_core::IndexKey::Column)
            .collect();
        let (def, _, commit_ts) =
            self.ordered_index_section(name, table, keys, desc, unique, None, true)?;
        self.index_ready(def.id)?;
        Ok((def.id, commit_ts))
    }

    /// **Test support:** creates ordered index `name` on `columns` of an **empty** table,
    /// ready at once. In one drained section it checks the table's row sequence was never
    /// allocated (one atomic load, ADR-0019: no scan), attaches the index
    /// (`ApplySink::index_added`, then `index_backfilled`: complete), commits `CreateIndex` at
    /// `T0`, then `IndexReady` at `T0 + 1`. Returns the index and `T0`.
    ///
    /// # Errors
    ///
    /// `InvalidSchema` (the index rules, a table that is not empty), `TableExists` for a taken
    /// name, `UnknownTable`, `Unsupported` for a storage without ordered indexes, `Poisoned`,
    /// `CommitOutcomeUnknown`.
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub fn create_ordered_index_empty(
        &self,
        name: &str,
        table: TableId,
        columns: Vec<ColumnId>,
        unique: bool,
    ) -> Result<(IndexId, Timestamp)> {
        let desc = vec![false; columns.len()];
        self.create_ordered_index_on_empty_table(name, table, columns, desc, unique)
    }

    /// The drained section of an online ordered `CreateIndex` (`empty`: requires a table that
    /// never allocated a row sequence and attaches the index complete). Returns the index, the
    /// table's definition at `T0`, and `T0`.
    #[allow(clippy::too_many_arguments)]
    fn ordered_index_section(
        &self,
        name: &str,
        table: TableId,
        keys: Vec<rizzdb_core::IndexKey>,
        desc: Vec<bool>,
        unique: bool,
        predicate: Option<rizzdb_core::IndexExpr>,
        empty: bool,
    ) -> Result<(IndexDef, TableDef, Timestamp)> {
        let mut section = self.ddl_section()?;
        let commit_ts = section.durable.meta().visible_ts.next();
        let (def, version, handle, table_def) = {
            let store = section.catalog.clone();
            let latest = store.catalog.latest_catalog_version();
            let table_def = store.catalog.table_def(latest, table)?.clone();
            let handle = store.table(table).clone();
            if store.catalog.ordered_indexes_of(latest, table).len() >= usize::from(u16::MAX)
                || handle
                    .storage()
                    .is_some_and(|lsm| lsm.index_tree_count() >= usize::from(u16::MAX))
            {
                return Err(Error::InvalidSchema {
                    kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                    message: format!(
                        "table {:?} already has the maximum number of ordered indexes ({})",
                        table_def.name,
                        u16::MAX
                    ),
                });
            }
            let next_id = store
                .catalog
                .indexes
                .iter()
                .map(|e| e.def.id.get())
                .max()
                .map_or(Some(0), |m| m.checked_add(1))
                .ok_or_else(|| Error::InvalidSchema {
                    kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                    message: "too many indexes".to_owned(),
                })?;
            let id = IndexId::new(next_id);
            let def = IndexDef {
                id,
                name: name.to_owned(),
                table,
                kind: IndexKind::Ordered {
                    keys,
                    desc,
                    unique,
                    predicate,
                },
            };
            def.validate(&table_def)?;
            if store
                .catalog
                .index_by_name(latest, table_def.name.schema(), &def.name)
                .is_some()
            {
                return Err(Error::TableExists { name: def.name });
            }
            if empty && handle.sink.sequence_allocated() {
                return Err(Error::InvalidSchema {
                    kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                    message: format!(
                        "create_ordered_index_empty on table {:?}, which is not empty",
                        table_def.name
                    ),
                });
            }
            (def, latest.next(), handle, table_def)
        };
        // Before anything is written: a storage without ordered indexes refuses here.
        if !handle.sink.supports_ordered_indexes() {
            return Err(Error::Unsupported {
                message: format!("ordered index {:?} on this table's storage", def.name),
            });
        }
        let create = Record::Catalog(CatalogRecord {
            commit_ts,
            catalog_version: version,
            change: CatalogChange::CreateIndex(def.clone()),
        });
        #[cfg(feature = "testing")]
        {
            let hook = self
                .hooks
                .create_index_hook
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(hook) = hook {
                hook();
            }
        }
        self.ddl_append(&mut section, &create, "create_ordered_index")?;
        section.push_history(&create);
        let _poison = self.poison_on_unwind();
        if let Err(e) = handle.sink.index_added(&def, &table_def, commit_ts) {
            self.close.poison();
            return Err(e);
        }
        if empty {
            handle.sink.index_backfilled(def.id);
            handle.sink.set_index_complete(def.id);
        }
        let entry_def = def.clone();
        let previous = self.publish_ddl(
            &mut section,
            commit_ts,
            |next| {
                next.catalog.add_index(IndexEntry {
                    commit_ts,
                    version,
                    def: entry_def,
                });
            },
            |section| section.publish(&create, &[]),
        );
        drop(section);
        drop(previous);
        Ok((def, table_def, commit_ts))
    }

    /// Commits `IndexReady` for ordered index `i` in a drained section (docs/internals/indexes-and-segments.md;
    /// the builder's last step). From its catalog version on, snapshots read the index.
    /// Returns its `T1`.
    ///
    /// # Errors
    ///
    /// `UnknownIndex` (also once dropped), `Poisoned`, `CommitOutcomeUnknown`.
    pub(crate) fn index_ready(&self, i: IndexId) -> Result<Timestamp> {
        let mut section = self.ddl_section()?;
        let (version, table_id) = {
            let store = &section.catalog;
            let latest = store.catalog.latest_catalog_version();
            let def = store.catalog.index_def(latest, i)?;
            if store.catalog.index_dropped(latest, i) {
                return Err(Error::UnknownIndex { index: i });
            }
            if let Some((_, reason)) = store.catalog.index_failed(latest, i) {
                return Err(Error::IndexBuildFailed {
                    index: i,
                    reason: reason.to_owned(),
                });
            }
            if let Some(t1) = store.catalog.index_ready(latest, i) {
                return Ok(t1);
            }
            (latest.next(), def.table)
        };
        let ready_ts = section.durable.meta().visible_ts.next();
        let ready = Record::Catalog(CatalogRecord {
            commit_ts: ready_ts,
            catalog_version: version,
            change: CatalogChange::IndexReady { index: i },
        });
        self.ddl_append(&mut section, &ready, "index_ready")?;
        section.push_history(&ready);
        let _poison = self.poison_on_unwind();
        let previous = self.publish_ddl(
            &mut section,
            ready_ts,
            |next| {
                next.catalog.add_lifecycle(crate::catalog::LifecycleEntry {
                    commit_ts: ready_ts,
                    version,
                    change: crate::catalog::Lifecycle::IndexReady(i),
                });
            },
            |section| {
                section.unfence_unique_build(table_id, i);
                section.publish(&ready, &[]);
            },
        );
        drop(section);
        drop(previous);
        self.lsm_env.progress.bump();
        Ok(ready_ts)
    }

    /// Commits `IndexFailed` for ordered index `i` in a drained section when its online build hits
    /// a permanent non-retryable error (docs/internals/indexes-and-segments.md): detaches the index tree from the table
    /// authority so future writes do not feed an unbuildable tree, publishes `err` for in-session
    /// `wait_index_ready` callers atomically with the catalog publication, and keeps the index
    /// definition in the catalog until `drop_index` (or table drop/truncate) removes it.
    ///
    /// Returns `Ok(None)` if the index was concurrently dropped, marked ready, or already failed.
    pub(crate) fn index_failed(&self, i: IndexId, err: Error) -> Result<Option<Timestamp>> {
        let mut section = self.ddl_section()?;
        let (version, table_id, table) = {
            let store = &section.catalog;
            let latest = store.catalog.latest_catalog_version();
            let Ok(def) = store.catalog.index_def(latest, i) else {
                return Ok(None);
            };
            if !def.is_ordered()
                || store.catalog.index_dropped(latest, i)
                || store.catalog.index_ready(latest, i).is_some()
                || store.catalog.index_failed(latest, i).is_some()
            {
                return Ok(None);
            }
            if def.is_unique()
                && unique_index_has_fk_dependent(&store.catalog, latest, def).is_some()
            {
                self.close.poison();
                return Err(Error::Poisoned);
            }
            let Some(table) = store.tables.get(&def.table).cloned() else {
                return Ok(None);
            };
            (latest.next(), def.table, table)
        };
        let reason = err.to_string();
        let fail_ts = section.durable.meta().visible_ts.next();
        let failed = Record::Catalog(CatalogRecord {
            commit_ts: fail_ts,
            catalog_version: version,
            change: CatalogChange::IndexFailed {
                index: i,
                reason: reason.clone(),
            },
        });
        self.ddl_append(&mut section, &failed, "index_failed")?;
        section.push_history(&failed);
        let _poison = self.poison_on_unwind();
        table.sink.index_dropped(i, fail_ts);
        let reason_arc: std::sync::Arc<str> = std::sync::Arc::from(reason.as_str());
        let previous = self.publish_ddl(
            &mut section,
            fail_ts,
            |next| {
                next.catalog.add_lifecycle(crate::catalog::LifecycleEntry {
                    commit_ts: fail_ts,
                    version,
                    change: crate::catalog::Lifecycle::IndexFailed(i, reason_arc),
                });
            },
            |section| {
                section.unfence_unique_build(table_id, i);
                self.builds.record_failure(i, err);
                section.publish(&failed, &[]);
            },
        );
        drop(section);
        drop(previous);
        self.reconcile_memory_budget();
        self.lsm_env.progress.bump();
        Ok(Some(fail_ts))
    }

    /// Drops index `i`, bitmap, ordered, fulltext, or JSON-bitmap, via the unified DDL engine
    /// (`docs/internals/indexes-and-segments.md` decision 7, `ADR-0060`).
    ///
    /// # Errors
    ///
    /// `UnknownIndex` (also for one dropped already), `ForeignKeyViolation`, `Poisoned`,
    /// `CommitOutcomeUnknown`.
    pub fn drop_index(&self, i: IndexId) -> Result<Timestamp> {
        self.drop_index_with_failure(i, None)
    }

    /// [`Self::drop_index`], either clearing any prior `build_failures` entry on explicit drop
    /// (`auto_failure == None`) or atomically recording `Some(err)` when an online unique-index
    /// build auto-drops on `UniqueViolation` (docs/internals/indexes-and-segments.md).
    pub(crate) fn drop_index_with_failure(
        &self,
        i: IndexId,
        auto_failure: Option<Error>,
    ) -> Result<Timestamp> {
        self.run_autocommit_ddl(|tx| {
            tx.drop_index_with_failure(i, auto_failure.clone())
                .map(|()| Some(()))
        })
        .map(|opt| opt.expect("drop_index always commits or errors").1)
    }

    /// Drops a live table and all of its live indexes atomically via the unified DDL engine
    /// (`ADR-0060`).
    ///
    /// # Errors
    ///
    /// `UnknownTable` (also for one dropped already), `ForeignKeyViolation`, `Poisoned`,
    /// `CommitOutcomeUnknown`.
    pub fn drop_table(&self, table: TableId) -> Result<Timestamp> {
        self.run_autocommit_ddl(|tx| tx.drop_table(table).map(|()| Some(())))
            .map(|opt| opt.expect("drop_table always commits or errors").1)
    }

    /// Creates a user-defined `ENUM` type (auto-commit DDL; `docs/internals/sql-and-types.md`).
    pub fn create_enum(
        &self,
        name: &rizzdb_core::ObjectName,
        labels: &[&str],
    ) -> Result<(rizzdb_core::EnumTypeId, Timestamp)> {
        self.run_autocommit_ddl(|tx| tx.create_enum(name, labels).map(Some))
            .map(|opt| opt.expect("create_enum always commits or errors"))
    }

    /// Adds a label to an existing `ENUM` type (auto-commit DDL; `docs/internals/sql-and-types.md`).
    ///
    /// Returns `Ok(Some(ts))` if added, or `Ok(None)` when `if_not_exists` is `true` and the label
    /// already existed.
    pub fn alter_enum_add_value(
        &self,
        name: &rizzdb_core::ObjectName,
        label: &str,
        placement: rizzdb_core::EnumPlacement,
        if_not_exists: bool,
    ) -> Result<Option<Timestamp>> {
        self.run_autocommit_ddl(|tx| {
            let added = tx.alter_enum_add_value(name, label, placement.clone(), if_not_exists)?;
            Ok(added.then_some(()))
        })
        .map(|opt| opt.map(|(_, ts)| ts))
    }

    /// Renames a label of an existing `ENUM` type (auto-commit DDL; `docs/internals/sql-and-types.md`).
    pub fn alter_enum_rename_value(
        &self,
        name: &rizzdb_core::ObjectName,
        old_label: &str,
        new_label: &str,
    ) -> Result<Option<Timestamp>> {
        self.run_autocommit_ddl(|tx| {
            tx.alter_enum_rename_value(name, old_label, new_label)?;
            Ok(tx.has_staged_ddl().then_some(()))
        })
        .map(|opt| opt.map(|(_, ts)| ts))
    }

    /// Renames an existing `ENUM` type (auto-commit DDL; `docs/internals/sql-and-types.md`).
    pub fn alter_enum_rename(
        &self,
        name: &rizzdb_core::ObjectName,
        new_name: &str,
    ) -> Result<Option<Timestamp>> {
        self.run_autocommit_ddl(|tx| {
            tx.alter_enum_rename(name, new_name)?;
            Ok(tx.has_staged_ddl().then_some(()))
        })
        .map(|opt| opt.map(|(_, ts)| ts))
    }

    /// Drops a user-defined `ENUM` type (auto-commit DDL; `docs/internals/sql-and-types.md`).
    pub fn drop_enum(
        &self,
        name: &rizzdb_core::ObjectName,
        if_exists: bool,
        cascade: bool,
    ) -> Result<Option<Timestamp>> {
        self.run_autocommit_ddl(|tx| {
            let dropped = tx.drop_enum(name, if_exists, cascade)?;
            Ok(dropped.then_some(()))
        })
        .map(|opt| opt.map(|(_, ts)| ts))
    }

    /// Reclaims table authorities, memtables, and storage tasks for dropped tables whose
    /// `DropTable` commit timestamp is at or below the current version horizon (so no active
    /// snapshot can ever read them).
    pub(crate) fn reap_dropped_tables(&self) {
        self.close.assert_not_held();
        if self.close.is_closed() {
            return;
        }
        let horizon = self.horizons().version;
        let has_reapable = {
            let snap = self.catalog_snapshot();
            snap.catalog.lifecycle.iter().any(|entry| {
                matches!(entry.change, crate::catalog::Lifecycle::DropTable(t)
                    if entry.commit_ts <= horizon && snap.tables.contains_key(&t))
            })
        };
        if !has_reapable {
            return;
        }
        let Some(mut section) = self.committer_section() else {
            return;
        };
        if self.close.is_poisoned() || self.close.is_closed() {
            return;
        }
        let horizon = self.horizons().version;
        let reap: Vec<TableId> = section
            .catalog
            .catalog
            .lifecycle
            .iter()
            .filter_map(|entry| match entry.change {
                crate::catalog::Lifecycle::DropTable(t)
                    if entry.commit_ts <= horizon && section.catalog.tables.contains_key(&t) =>
                {
                    Some(t)
                }
                _ => None,
            })
            .collect();
        if reap.is_empty() {
            return;
        }
        let mut next = (*section.catalog).clone();
        for &table in &reap {
            next.tables.remove(&table);
        }
        let next = Arc::new(next);
        let previous = std::mem::replace(&mut section.catalog, Arc::clone(&next));
        let _cell_prev = self.catalog.swap(&self.locks, next);
        drop(section);
        drop(previous);
        drop(_cell_prev);
        for table in reap {
            self.clear_table_jsonb_path_stats(table);
            self.remove_storage_task(table);
        }
        self.reconcile_memory_budget();
    }

    /// Truncates a live table at the metadata level via the unified DDL engine (`ADR-0060`):
    /// drops the old table (and its live indexes) and creates an empty replacement table with the
    /// same name, live schema, storage kind, and indexes in a single atomic commit.
    ///
    /// Returns `(new_table_id, approx_removed_rows, commit_ts)`.
    ///
    /// # Errors
    ///
    /// `UnknownTable` (also if dropped), `ForeignKeyViolation` (if another live table holds a
    /// foreign key referencing `table`), `InvalidSchema`, `Poisoned`, `CommitOutcomeUnknown`.
    pub fn truncate_table(&self, table: TableId) -> Result<(TableId, u64, Timestamp)> {
        self.close.check_live()?;
        // Estimate pre-truncate row count outside `CommitSection`: exact for small tables
        // (<= 4096 rows), O(1) metadata estimate for large tables.
        let approx_rows = {
            let ro = self.begin_read_only();
            ro.pin.check_live()?;
            let old_def = ro
                .catalog
                .catalog
                .table_def(ro.snapshot().catalog_version, table)?;
            let authority = ro
                .catalog
                .tables
                .get(&table)
                .ok_or(Error::UnknownTable { table })?;
            let est = authority
                .reader
                .estimate(crate::table::EstimateRequest::RunRows);
            if est.is_some_and(|n| n > 4096) {
                est.unwrap_or(0)
            } else {
                let mut scan = authority.reader.scan(
                    ro.snapshot().read_ts,
                    crate::table::ScanRequest::columns(
                        crate::table::RowIdRange::all(),
                        old_def,
                        &[],
                        &[],
                    ),
                )?;
                let mut count = 0u64;
                loop {
                    let chunk = scan.next_chunk(4097)?;
                    count += chunk.fetched.len() as u64;
                    if !chunk.more || count > 4096 {
                        break;
                    }
                }
                if count > 4096 {
                    est.unwrap_or(count)
                } else {
                    count
                }
            }
        };

        let (new_table_id, commit_ts) = self
            .run_autocommit_ddl(|tx| {
                let id = tx.truncate_table(table)?;
                Ok(Some(tx.resolve_committed_table_id(id)))
            })?
            .expect("truncate_table always commits or errors");
        Ok((new_table_id, approx_rows, commit_ts))
    }
}

/// Returns `Some((child_table, constraint_name))` if unique index `def` is the sole unique backing
/// index (neither covered by the parent table's primary key nor by another ready unique index) for
/// at least one live foreign key constraint at `version`.
pub(crate) fn unique_index_has_fk_dependent(
    catalog: &crate::catalog::Catalog,
    version: rizzdb_core::CatalogVersion,
    def: &IndexDef,
) -> Option<(String, String)> {
    let parent_def = catalog.table_def(version, def.table).ok()?;
    let mut target_sorted = def.columns().to_vec();
    target_sorted.sort();
    let mut pk_sorted = parent_def.primary_key.clone();
    pk_sorted.sort();
    let backed_by_pk = parent_def.has_primary_key() && pk_sorted == target_sorted;
    let backed_by_other_unique = !backed_by_pk
        && catalog
            .ordered_indexes_of(version, def.table)
            .into_iter()
            .any(|other| {
                if other.id == def.id
                    || !other.is_unique()
                    || catalog.index_ready(version, other.id).is_none()
                {
                    return false;
                }
                let mut cols = other.columns().to_vec();
                cols.sort();
                cols == target_sorted
            });
    if backed_by_pk || backed_by_other_unique {
        return None;
    }
    for t in catalog.live_tables(version) {
        for fk in &t.constraints.foreign_keys {
            if fk.parent_table == def.table {
                let mut pcols = fk.parent_columns.clone();
                pcols.sort();
                if pcols == target_sorted {
                    return Some((t.name.display_sql(), t.effective_fk_name(fk)));
                }
            }
        }
    }
    None
}
