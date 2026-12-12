//! DDL: tables, indexes and schema changes.

use rizzdb_core::{
    BitmapColumn, ColumnDef, ColumnId, Error, IndexDef, IndexId, Result, TableDef, TableDefInput,
    TableId, Timestamp, Value,
};
use rizzdb_log::{CatalogChange, CatalogRecord, Record};

use crate::catalog::{CatalogEntry, CatalogSnapshot, IndexEntry};
use crate::open::lsm_unsupported;
use crate::{EngineInner, RepId, RowStorage, anatomy, index};
use rizzdb_base::sync::{Arc, Ordering, write};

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

    /// Appends a DDL record durably in a drained section (append and sync: DDL drains, ADR
    /// 0023 scope), then lets the watermarks follow the WAL. An unknown outcome poisons.
    pub(crate) fn ddl_append(
        &self,
        section: &mut crate::CommitGuard<'_>,
        record: &Record,
        what: &str,
    ) -> Result<()> {
        match section.durable.commit(record) {
            Ok(()) => {
                self.note_durable_append(section, record.commit_ts());
                Ok(())
            }
            Err(Error::CommitOutcomeUnknown) => {
                self.poison();
                Err(Error::CommitOutcomeUnknown)
            }
            // A sync failure of a leader that has not poisoned the engine yet.
            Err(Error::Poisoned) => {
                self.poison();
                Err(Error::Poisoned)
            }
            Err(e @ Error::TransactionTooLarge { .. }) => Err(e),
            Err(e) => panic!("engine bug: durable layer rejected a validated {what}: {e}"),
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
    /// constraints; ADR-0056).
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
    /// `unique_indexes` is empty, `CatalogChange::CreateTableWithIndexes` otherwise, ADR-0056
    /// amendment), single fsync, and single `catalog.swap`.
    ///
    /// When `if_not_exists` is `true` and a live table with `input.name` already exists, returns
    /// `Ok(None)` without modifying the catalog. Index-name collisions on a newly created table
    /// always return `Err(Error::TableExists { .. })` (even when `if_not_exists` is `true`),
    /// leaving neither a visible table nor any stray indexes.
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
        let Some(mut section) = self.committer_section() else {
            return Err(Error::Poisoned);
        };
        section.set_kind(anatomy::SectionKind::Ddl);
        if self.poisoned.load(Ordering::Acquire) {
            return Err(Error::Poisoned);
        }
        let mut constraints = constraints;
        // The section's snapshot for the id, version and name checks (stable: DDL drains).
        let (def, index_defs, version) = {
            let store = section.catalog.clone();
            let latest = store.catalog.latest_catalog_version();
            if store.catalog.table_by_name(latest, &input.name).is_ok() {
                if if_not_exists {
                    return Ok(None);
                }
                return Err(Error::TableExists { name: input.name });
            }
            let id = TableId::new(u32::try_from(store.catalog.table_count()).map_err(|_| {
                Error::InvalidSchema {
                    message: "too many tables".to_owned(),
                }
            })?);
            for fk in &mut constraints.foreign_keys {
                if fk.parent_table == rizzdb_core::ForeignKeyConstraint::SELF_TABLE_SENTINEL {
                    fk.parent_table = id;
                }
            }
            // Chosen at creation from explicit DDL override or engine configuration.
            let storage = if let Some(explicit) = storage_override {
                explicit
            } else if self.config.row_storage == RowStorage::Column
                || self.config.column_primary_tables.contains(&input.name)
            {
                rizzdb_core::TableStorage::Column
            } else if self.config.row_storage == RowStorage::Lsm {
                rizzdb_core::TableStorage::Lsm
            } else {
                rizzdb_core::TableStorage::Reference
            };
            let def = TableDef {
                id,
                name: input.name,
                columns: input.columns,
                primary_key: input.primary_key,
                storage,
                evolution: Default::default(),
                constraints,
            };
            def.validate()?;
            // A column-primary name under a reference engine, checked after schema and name
            // validation.
            if def.storage.is_lsm() && self.config.row_storage == RowStorage::Reference {
                return Err(lsm_unsupported(&def.name));
            }
            // Validate all inline unique indexes and reserve their IDs/names atomically before
            // touching the WAL so any collision or schema error leaves nothing behind.
            let base_idx = store.catalog.indexes.len();
            let mut index_defs: Vec<IndexDef> = Vec::with_capacity(unique_indexes.len());
            let mut seen_names = std::collections::BTreeSet::new();
            for (offset, (idx_name, cols)) in unique_indexes.into_iter().enumerate() {
                let idx_id = IndexId::new(u32::try_from(base_idx + offset).map_err(|_| {
                    Error::InvalidSchema {
                        message: "too many indexes".to_owned(),
                    }
                })?);
                let desc = vec![false; cols.len()];
                let idx_def = IndexDef {
                    id: idx_id,
                    name: idx_name,
                    table: id,
                    kind: rizzdb_core::IndexKind::Ordered {
                        columns: cols,
                        desc,
                        unique: true,
                    },
                };
                idx_def.validate(&def)?;
                if !seen_names.insert(idx_def.name.clone())
                    || store.catalog.indexes.iter().any(|e| {
                        e.def.name == idx_def.name && !store.catalog.index_dropped(latest, e.def.id)
                    })
                {
                    return Err(Error::TableExists { name: idx_def.name });
                }
                index_defs.push(idx_def);
            }
            // Re-validate foreign keys atomically inside `committer_section` against `latest`
            // (and against `index_defs` for self-references) so concurrent `DROP TABLE` /
            // `TRUNCATE` / `DROP INDEX` cannot leave a newly created table pointing at a dropped
            // parent or unindexed column (ADR-0017).
            for fk in &def.constraints.foreign_keys {
                let mut target_sorted = fk.parent_columns.clone();
                target_sorted.sort();
                if fk.parent_table == id {
                    let mut pk_sorted = def.primary_key.clone();
                    pk_sorted.sort();
                    let matches_pk = def.has_primary_key() && pk_sorted == target_sorted;
                    let matches_unique = !matches_pk
                        && index_defs.iter().any(|ix| {
                            let mut cols = ix.columns().to_vec();
                            cols.sort();
                            cols == target_sorted
                        });
                    if !matches_pk && !matches_unique {
                        return Err(Error::InvalidSchema {
                            message: format!(
                                "foreign key on {:?} requires a primary key or unique index on referenced columns",
                                def.name
                            ),
                        });
                    }
                    continue;
                }
                let parent_def = store.catalog.table_def(latest, fk.parent_table)?;
                let mut pk_sorted = parent_def.primary_key.clone();
                pk_sorted.sort();
                let matches_pk = parent_def.has_primary_key() && pk_sorted == target_sorted;
                let matches_ready_unique = !matches_pk
                    && store
                        .catalog
                        .ordered_indexes_of(latest, fk.parent_table)
                        .into_iter()
                        .any(|ix| {
                            if !ix.is_unique() || store.catalog.index_ready(latest, ix.id).is_none()
                            {
                                return false;
                            }
                            let mut cols = ix.columns().to_vec();
                            cols.sort();
                            cols == target_sorted
                        });
                if !matches_pk && !matches_ready_unique {
                    return Err(Error::InvalidSchema {
                        message: format!(
                            "foreign key on {:?} requires a primary key or ready unique index on referenced table {:?}",
                            def.name, parent_def.name
                        ),
                    });
                }
            }
            (def, index_defs, latest.next())
        };
        let id = def.id;
        let commit_ts = section.durable.meta().visible_ts.next();
        let change = if index_defs.is_empty() {
            CatalogChange::CreateTable(def.clone())
        } else {
            CatalogChange::CreateTableWithIndexes {
                table: def.clone(),
                indexes: index_defs.clone(),
            }
        };
        let record = Record::Catalog(CatalogRecord {
            commit_ts,
            catalog_version: version,
            change,
        });
        self.ddl_append(&mut section, &record, "create_table")?;
        let _poison = crate::PoisonOnUnwind(&self.poisoned);
        section.push_history(&record);
        let table = Self::new_authority(
            &self.config,
            &self.locks,
            &self.lsm_env,
            &def,
            commit_ts,
            0,
            None,
        )
        .expect("the configuration chose the table's storage kind");
        let is_lsm = table.storage().is_some();
        if let Some(storage) = table.storage() {
            storage.start_storage();
        }
        for idx in &index_defs {
            if let Err(e) = table.sink.index_added(idx, &def, commit_ts) {
                self.poison();
                return Err(e);
            }
            table.sink.index_backfilled(idx.id);
            table.sink.set_index_complete(idx.id);
        }
        let previous = self.publish_ddl(
            &mut section,
            commit_ts,
            |next| {
                next.add_table(
                    CatalogEntry {
                        commit_ts,
                        version,
                        def,
                    },
                    table,
                );
                for idx in index_defs {
                    let idx_id = idx.id;
                    next.catalog.add_index(IndexEntry {
                        commit_ts,
                        version,
                        def: idx,
                    });
                    next.catalog.add_lifecycle(crate::catalog::LifecycleEntry {
                        commit_ts,
                        version,
                        change: crate::catalog::Lifecycle::IndexReady(idx_id),
                    });
                }
            },
            |section| {
                section.publish(&record, &[]);
            },
        );
        drop(section);
        drop(previous);
        if is_lsm {
            self.spawn_storage_task(id);
        }
        Ok(Some((id, commit_ts)))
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
        let change = rizzdb_core::SchemaChange::AddColumn { column, default };
        let (def, ts) = self.alter_table(table, change)?;
        let c = ColumnId::new(u16::try_from(def.columns.len() - 1).expect("slot count fits u16"));
        Ok((c, ts))
    }

    /// Renames a live column (auto-commit DDL; running writers are not affected).
    ///
    /// # Errors
    ///
    /// As [`Self::add_column`]; `InvalidSchema` for a dropped or unknown slot.
    pub fn rename_column(&self, table: TableId, column: ColumnId, name: &str) -> Result<Timestamp> {
        let change = rizzdb_core::SchemaChange::RenameColumn {
            column,
            name: name.to_owned(),
        };
        self.alter_table(table, change).map(|(_, ts)| ts)
    }

    /// Drops a live column other than the primary key (auto-commit DDL): it reads `Null` and
    /// leaves names and `SELECT *` from the commit on; LSM compactions remove its data once no
    /// older snapshot can read it.
    ///
    /// # Errors
    ///
    /// As [`Self::rename_column`]; `ColumnInUse` if an index references it.
    pub fn drop_column(&self, table: TableId, column: ColumnId) -> Result<Timestamp> {
        self.alter_table(table, rizzdb_core::SchemaChange::DropColumn { column })
            .map(|(_, ts)| ts)
    }

    /// Shared implementation of `add_column`, `rename_column`, and `drop_column`: validates
    /// against the latest catalog, commits the `AlterTable` record and publishes the new
    /// definition, with the table's `schema_changed` before the commit timestamp becomes
    /// visible.
    fn alter_table(
        &self,
        table: TableId,
        change: rizzdb_core::SchemaChange,
    ) -> Result<(TableDef, Timestamp)> {
        let altered = self.alter_table_in_section(table, change);
        // A shape change froze the table's memtable in the section; its storage task is woken
        // with the section released.
        self.wake_storage_news();
        altered
    }

    fn alter_table_in_section(
        &self,
        table: TableId,
        change: rizzdb_core::SchemaChange,
    ) -> Result<(TableDef, Timestamp)> {
        let Some(mut section) = self.committer_section() else {
            return Err(Error::Poisoned);
        };
        section.set_kind(anatomy::SectionKind::Ddl);
        if self.poisoned.load(Ordering::Acquire) {
            return Err(Error::Poisoned);
        }
        let commit_ts = section.durable.meta().visible_ts.next();
        let (def, version, table_handle) =
            {
                let store = section.catalog.clone();
                let latest = store.catalog.latest_catalog_version();
                let current = store.catalog.table_def(latest, table)?;
                if let rizzdb_core::SchemaChange::DropColumn { column } = &change {
                    // Dropped indexes no longer reference the column.
                    let indexed = store.catalog.indexes.iter().any(|e| {
                        e.def.table == table
                            && e.def.columns().contains(column)
                            && !store.catalog.index_dropped(latest, e.def.id)
                    });
                    if indexed {
                        return Err(Error::ColumnInUse {
                            table,
                            column: *column,
                        });
                    }
                    if let Some(fk) = current.constraints.foreign_keys.iter().find(|fk| {
                        fk.columns.contains(column)
                            || (fk.parent_table == table && fk.parent_columns.contains(column))
                    }) {
                        return Err(Error::ForeignKeyViolation {
                            table: current.name.clone(),
                            constraint: fk
                                .name
                                .clone()
                                .unwrap_or_else(|| format!("{}_fkey", current.name)),
                        });
                    }
                    for other in store.catalog.live_tables(latest) {
                        if other.id == table {
                            continue;
                        }
                        if let Some(fk) = other.constraints.foreign_keys.iter().find(|fk| {
                            fk.parent_table == table && fk.parent_columns.contains(column)
                        }) {
                            return Err(Error::ForeignKeyViolation {
                                table: other.name.clone(),
                                constraint: fk
                                    .name
                                    .clone()
                                    .unwrap_or_else(|| format!("{}_fkey", other.name)),
                            });
                        }
                    }
                }
                let version = latest.next();
                let def = current.evolve(&change, commit_ts, version.get())?;
                (def, version, store.table(table).clone())
            };
        let record = Record::Catalog(CatalogRecord {
            commit_ts,
            catalog_version: version,
            change: CatalogChange::AlterTable { table, change },
        });
        self.ddl_append(&mut section, &record, "alter_table")?;
        section.push_history(&record);
        let _poison = crate::PoisonOnUnwind(&self.poisoned);
        let published = def.clone();
        let previous = self.publish_ddl(
            &mut section,
            commit_ts,
            |next| {
                next.catalog.add_table(CatalogEntry {
                    commit_ts,
                    version,
                    def: published,
                });
            },
            |section| {
                table_handle.sink.schema_changed(&def, commit_ts);
                section.publish(&record, &[]);
            },
        );
        drop(section);
        drop(previous);
        Ok((def, commit_ts))
    }

    /// Creates a bitmap index on one column (auto-commit DDL, ADR-0008/ADR-0012): one unbanded
    /// position.
    pub fn create_index(
        &self,
        name: &str,
        table: TableId,
        column: ColumnId,
    ) -> Result<(IndexId, Timestamp)> {
        self.create_bitmap_index(name, table, &[BitmapColumn::plain(column)])
    }

    /// Creates a bitmap index over `columns` (its positions, ADR-0033), banded or not.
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
        self.bitmap_index_section(name, table, columns)
    }

    /// The drained section of a bitmap `CreateIndex`.
    fn bitmap_index_section(
        &self,
        name: &str,
        table: TableId,
        columns: &[BitmapColumn],
    ) -> Result<(IndexId, Timestamp)> {
        let Some(mut section) = self.committer_section() else {
            return Err(Error::Poisoned);
        };
        section.set_kind(anatomy::SectionKind::Ddl);
        if self.poisoned.load(Ordering::Acquire) {
            return Err(Error::Poisoned);
        }
        let (def, version, default) =
            {
                let store = section.catalog.clone();
                let latest = store.catalog.latest_catalog_version();
                let table_def = store.catalog.table_def(latest, table)?;
                let id =
                    IndexId::new(u32::try_from(store.catalog.indexes.len()).map_err(|_| {
                        Error::InvalidSchema {
                            message: "too many indexes".to_owned(),
                        }
                    })?);
                let def = IndexDef {
                    id,
                    name: name.to_owned(),
                    table,
                    kind: rizzdb_core::IndexKind::Bitmap {
                        columns: columns.to_vec(),
                    },
                };
                def.validate(table_def)?;
                // A dropped index's name is free again.
                if store.catalog.indexes.iter().any(|e| {
                    e.def.name == def.name && !store.catalog.index_dropped(latest, e.def.id)
                }) {
                    return Err(Error::TableExists { name: def.name });
                }
                let default: Vec<Value> = def
                    .bitmap_positions()
                    .iter()
                    .map(|p| table_def.default_of(p.column).clone())
                    .collect();
                (def, latest.next(), default)
            };
        let commit_ts = section.durable.meta().visible_ts.next();
        let record = Record::Catalog(CatalogRecord {
            commit_ts,
            catalog_version: version,
            change: CatalogChange::CreateIndex(def.clone()),
        });
        self.ddl_append(&mut section, &record, "create_index")?;
        section.push_history(&record);
        let id = def.id;
        let shared = index::IndexShared::new(def.clone(), default);
        let _poison = crate::PoisonOnUnwind(&self.poisoned);
        let previous = self.publish_ddl(
            &mut section,
            commit_ts,
            |next| {
                next.catalog.add_index(IndexEntry {
                    commit_ts,
                    version,
                    def,
                });
            },
            |section| {
                // Inserted before publication, so a snapshot that sees the index finds it.
                write(&self.reps.indexes).insert(id, Arc::new(shared));
                section.publish(&record, &[]);
            },
        );
        drop(section);
        drop(previous);
        self.add_rep(RepId::Index(id));
        self.spawn_task(RepId::Index(id));
        Ok((id, commit_ts))
    }

    /// Creates ordered index `name` on `columns` of `table` (ADR-0030 decisions 1–2) and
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
        let (def, table_def, commit_ts) =
            self.ordered_index_section(name, table, columns, desc, unique, false)?;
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
        let (def, _, commit_ts) =
            self.ordered_index_section(name, table, columns, desc, unique, true)?;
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

    /// The drained section of an ordered `CreateIndex` (`empty`: requires a table that never
    /// allocated a row sequence and attaches the index complete). Returns the index, the table's
    /// definition at `T0` and `T0`.
    fn ordered_index_section(
        &self,
        name: &str,
        table: TableId,
        columns: Vec<ColumnId>,
        desc: Vec<bool>,
        unique: bool,
        empty: bool,
    ) -> Result<(IndexDef, TableDef, Timestamp)> {
        let Some(mut section) = self.committer_section() else {
            return Err(Error::Poisoned);
        };
        section.set_kind(anatomy::SectionKind::Ddl);
        if self.poisoned.load(Ordering::Acquire) {
            return Err(Error::Poisoned);
        }
        let commit_ts = section.durable.meta().visible_ts.next();
        let (def, version, handle, table_def) =
            {
                let store = section.catalog.clone();
                let latest = store.catalog.latest_catalog_version();
                let table_def = store.catalog.table_def(latest, table)?.clone();
                let id =
                    IndexId::new(u32::try_from(store.catalog.indexes.len()).map_err(|_| {
                        Error::InvalidSchema {
                            message: "too many indexes".to_owned(),
                        }
                    })?);
                let def = IndexDef {
                    id,
                    name: name.to_owned(),
                    table,
                    kind: rizzdb_core::IndexKind::Ordered {
                        columns,
                        desc,
                        unique,
                    },
                };
                def.validate(&table_def)?;
                if store.catalog.indexes.iter().any(|e| {
                    e.def.name == def.name && !store.catalog.index_dropped(latest, e.def.id)
                }) {
                    return Err(Error::TableExists { name: def.name });
                }
                let handle = store.table(table).clone();
                if empty && handle.sink.sequence_allocated() {
                    return Err(Error::InvalidSchema {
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
        // The index joins the table's storage only after its `CreateIndex` is appended (the
        // section is drained: no commit lands in between), so no flush can install a tree of a
        // create whose append failed (a refused or unknown append leaves no trace of the id
        // outside the log; ids stay dense, per the meta rules).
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
        let _poison = crate::PoisonOnUnwind(&self.poisoned);
        if let Err(e) = handle.sink.index_added(&def, &table_def, commit_ts) {
            // Unreachable for a storage that supports ordered indexes; the record is in the
            // log, so the engine cannot go on without the index.
            self.poisoned.store(true, Ordering::Release);
            return Err(e);
        }
        // The empty create's index is marked complete only once its `CreateIndex` is durable,
        // so a flush cannot persist `(id, Backfilled)` for an undone create whose id would be
        // reused by the next create.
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

    /// Commits `IndexReady` for ordered index `i` in a drained section (ADR-0030 decision 6;
    /// the builder's last step). From its catalog version on, snapshots read the index.
    /// Returns its `T1`.
    ///
    /// # Errors
    ///
    /// `UnknownIndex` (also once dropped), `Poisoned`, `CommitOutcomeUnknown`.
    pub(crate) fn index_ready(&self, i: IndexId) -> Result<Timestamp> {
        let Some(mut section) = self.committer_section() else {
            return Err(Error::Poisoned);
        };
        section.set_kind(anatomy::SectionKind::Ddl);
        if self.poisoned.load(Ordering::Acquire) {
            return Err(Error::Poisoned);
        }
        let version = {
            let store = &section.catalog;
            let latest = store.catalog.latest_catalog_version();
            store.catalog.index_def(latest, i)?;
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
            latest.next()
        };
        let ready_ts = section.durable.meta().visible_ts.next();
        let ready = Record::Catalog(CatalogRecord {
            commit_ts: ready_ts,
            catalog_version: version,
            change: CatalogChange::IndexReady { index: i },
        });
        self.ddl_append(&mut section, &ready, "index_ready")?;
        section.push_history(&ready);
        let _poison = crate::PoisonOnUnwind(&self.poisoned);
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
            |section| section.publish(&ready, &[]),
        );
        drop(section);
        drop(previous);
        // `wait_index_ready` sleeps on the progress generation.
        self.lsm_env.progress.bump();
        Ok(ready_ts)
    }

    /// Commits `IndexFailed` for ordered index `i` in a drained section when its online build hits
    /// a permanent non-retryable error (ADR-0030): detaches the index tree from the table
    /// authority so future writes do not feed an unbuildable tree, publishes `err` for in-session
    /// `wait_index_ready` callers atomically with the catalog publication, and keeps the index
    /// definition in the catalog until `drop_index` (or table drop/truncate) removes it.
    ///
    /// Returns `Ok(None)` if the index was concurrently dropped, marked ready, or already failed.
    pub(crate) fn index_failed(&self, i: IndexId, err: Error) -> Result<Option<Timestamp>> {
        let Some(mut section) = self.committer_section() else {
            return Err(Error::Poisoned);
        };
        section.set_kind(anatomy::SectionKind::Ddl);
        if self.poisoned.load(Ordering::Acquire) {
            return Err(Error::Poisoned);
        }
        let (version, table) = {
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
            let Some(table) = store.tables.get(&def.table).cloned() else {
                return Ok(None);
            };
            (latest.next(), table)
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
        let _poison = crate::PoisonOnUnwind(&self.poisoned);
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
                self.builds
                    .build_failures
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(i, err);
                section.publish(&failed, &[]);
            },
        );
        drop(section);
        drop(previous);
        self.reconcile_memory_budget();
        self.lsm_env.progress.bump();
        Ok(Some(fail_ts))
    }

    /// Drops index `i`, bitmap or ordered, in a drained section (ADR-0030 decision 7):
    /// `DropIndex` at `ts`, after which every read of it answers `NotCovered` (older snapshots
    /// included) and the automatic planner falls back. A bitmap index's writer leaves the
    /// commit section and its task stops; an ordered index leaves its table's storage
    /// (`ApplySink::index_dropped`; its tree leaves the next manifest edit) and its build, if
    /// any, ends. A drop of an ordered index moves its table's `index_version`, so in-flight
    /// writers of the table retry with `SchemaChanged`. Its files go through the retirement
    /// path once no root holds them. Returns `ts`.
    ///
    /// # Errors
    ///
    /// `UnknownIndex` (also for one dropped already), `Poisoned`, `CommitOutcomeUnknown`.
    pub fn drop_index(&self, i: IndexId) -> Result<Timestamp> {
        self.drop_index_with_failure(i, None)
    }

    /// [`Self::drop_index`], either clearing any prior `build_failures` entry on explicit drop
    /// (`auto_failure == None`) or atomically recording `Some(err)` when an online unique-index
    /// build auto-drops on `UniqueViolation` (ADR-0030 decision 5).
    pub(crate) fn drop_index_with_failure(
        &self,
        i: IndexId,
        auto_failure: Option<Error>,
    ) -> Result<Timestamp> {
        let rep = RepId::Index(i);
        let Some(mut section) = self.committer_section() else {
            return Err(Error::Poisoned);
        };
        section.set_kind(anatomy::SectionKind::Ddl);
        if self.poisoned.load(Ordering::Acquire) {
            return Err(Error::Poisoned);
        }
        let (version, change, ordered) = {
            let store = &section.catalog;
            let latest = store.catalog.latest_catalog_version();
            let def = store.catalog.index_def(latest, i)?;
            if store.catalog.index_dropped(latest, i) {
                return Err(Error::UnknownIndex { index: i });
            }
            if auto_failure.is_none() && def.is_unique() {
                let parent_def = store.catalog.table_def(latest, def.table)?;
                let mut target_sorted = def.columns().to_vec();
                target_sorted.sort();
                let mut pk_sorted = parent_def.primary_key.clone();
                pk_sorted.sort();
                let backed_by_pk = parent_def.has_primary_key() && pk_sorted == target_sorted;
                let backed_by_other_unique = !backed_by_pk
                    && store
                        .catalog
                        .ordered_indexes_of(latest, def.table)
                        .into_iter()
                        .any(|other| {
                            if other.id == i
                                || !other.is_unique()
                                || store.catalog.index_ready(latest, other.id).is_none()
                            {
                                return false;
                            }
                            let mut cols = other.columns().to_vec();
                            cols.sort();
                            cols == target_sorted
                        });
                if !backed_by_pk && !backed_by_other_unique {
                    for t in store.catalog.live_tables(latest) {
                        for fk in &t.constraints.foreign_keys {
                            if fk.parent_table == def.table {
                                let mut pcols = fk.parent_columns.clone();
                                pcols.sort();
                                if pcols == target_sorted {
                                    return Err(Error::ForeignKeyViolation {
                                        table: t.name.clone(),
                                        constraint: fk
                                            .name
                                            .clone()
                                            .unwrap_or_else(|| format!("{}_fkey", t.name)),
                                    });
                                }
                            }
                        }
                    }
                }
            }
            let ordered = def.is_ordered().then(|| store.table(def.table).clone());
            (
                latest.next(),
                CatalogChange::DropIndex { index: i },
                ordered,
            )
        };
        let commit_ts = section.durable.meta().visible_ts.next();
        let record = Record::Catalog(CatalogRecord {
            commit_ts,
            catalog_version: version,
            change,
        });
        self.ddl_append(&mut section, &record, "drop")?;
        section.push_history(&record);
        let _poison = crate::PoisonOnUnwind(&self.poisoned);
        if let Some(table) = &ordered {
            // Drained: no commit applies between the record and the detach.
            table.sink.index_dropped(i, commit_ts);
        }
        let lifecycle = crate::catalog::Lifecycle::DropIndex(i);
        let locks = self.locks.clone();
        let previous = self.publish_ddl(
            &mut section,
            commit_ts,
            |next| {
                next.catalog.add_lifecycle(crate::catalog::LifecycleEntry {
                    commit_ts,
                    version,
                    change: lifecycle,
                });
            },
            |section| {
                // A representation's writer leaves the commit section with the drop; its root
                // empties and its epoch moves, so a build in progress cannot attach.
                section.sync.retire(rep);
                if let Some(s) = self.index_state(i) {
                    s.clear_cached_bytes();
                    section.sync.retired.push(s.rep.reset(&locks));
                }
                {
                    let mut failures = self
                        .builds
                        .build_failures
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    match auto_failure {
                        Some(err) => {
                            failures.insert(i, err);
                        }
                        None => {
                            failures.remove(&i);
                        }
                    }
                }
                section.publish(&record, &[]);
            },
        );
        drop(section);
        drop(previous);
        #[cfg(feature = "testing")]
        {
            let hook = self
                .hooks
                .drop_index_hook
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(hook) = hook {
                hook();
            }
        }
        // Outside the section: the maps, the task and the build. The removal notifies the
        // index's waits (`wait_for_index` answers `false` for an index no longer in the map).
        let removed = write(&self.reps.indexes).remove(&i);
        if let Some(shared) = removed {
            shared.rep.control().notify();
        }
        self.remove_rep(rep);
        self.end_dropped_build(i);
        self.fts.remove_index(i, self.vfs.as_ref());
        self.json_bitmaps.remove_index(i, self.vfs.as_ref());
        self.reconcile_memory_budget();
        self.lsm_env.progress.bump();
        Ok(commit_ts)
    }

    /// Drops a live table and all of its live indexes atomically in one drained `CommitSection`
    /// and one WAL sync (auto-commit DDL). Older snapshots that began before the drop continue to
    /// read the table; newer transactions see `UnknownTable` and may reuse the table name. Once
    /// the version horizon advances past the drop commit, the table authority, memtables,
    /// storage task, and on-disk files are reclaimed.
    ///
    /// # Errors
    ///
    /// `UnknownTable` (also for one dropped already), `Poisoned`, `CommitOutcomeUnknown`.
    pub fn drop_table(&self, table: TableId) -> Result<Timestamp> {
        let Some(mut section) = self.committer_section() else {
            return Err(Error::Poisoned);
        };
        section.set_kind(anatomy::SectionKind::Ddl);
        if self.poisoned.load(Ordering::Acquire) {
            return Err(Error::Poisoned);
        }
        let (old_table_handle, old_indexes) = {
            let store = &section.catalog;
            let latest = store.catalog.latest_catalog_version();
            store.catalog.table_def(latest, table)?;
            for other in store.catalog.live_tables(latest) {
                if other.id == table {
                    continue;
                }
                if let Some(fk) = other
                    .constraints
                    .foreign_keys
                    .iter()
                    .find(|fk| fk.parent_table == table)
                {
                    return Err(Error::ForeignKeyViolation {
                        table: other.name.clone(),
                        constraint: fk
                            .name
                            .clone()
                            .unwrap_or_else(|| format!("{}_fkey", other.name)),
                    });
                }
            }
            let old_handle = store.table(table).clone();
            let old_idx_ids = store.catalog.live_indexes_of(latest, table);
            let old_idx_defs: Vec<IndexDef> = old_idx_ids
                .iter()
                .map(|&id| {
                    store
                        .catalog
                        .index_def(latest, id)
                        .expect("live index exists")
                        .clone()
                })
                .collect();
            (old_handle, old_idx_defs)
        };

        // Append `DropIndex` for every live index plus `DropTable` unsynced inside the drained
        // `CommitSection`, then fsync once so no crash can expose a half-dropped table.
        let mut records: Vec<(
            Timestamp,
            rizzdb_core::CatalogVersion,
            Record,
            CatalogChange,
        )> = Vec::with_capacity(old_indexes.len() + 1);
        let mut next_ver = section.catalog.catalog.latest_catalog_version();
        let mut push_change = |change: CatalogChange| -> Result<()> {
            next_ver = next_ver.next();
            let ts = section.durable.meta().visible_ts.next();
            let rec = Record::Catalog(CatalogRecord {
                commit_ts: ts,
                catalog_version: next_ver,
                change: change.clone(),
            });
            match section.durable.append(&rec) {
                Ok(()) => {
                    records.push((ts, next_ver, rec, change));
                    Ok(())
                }
                Err(Error::CommitOutcomeUnknown) => {
                    self.poison();
                    Err(Error::CommitOutcomeUnknown)
                }
                Err(Error::Poisoned) => {
                    self.poison();
                    Err(Error::Poisoned)
                }
                Err(e @ Error::TransactionTooLarge { .. }) => Err(e),
                Err(e) => {
                    panic!("engine bug: durable layer rejected validated drop_table: {e}")
                }
            }
        };
        for old_idx in &old_indexes {
            push_change(CatalogChange::DropIndex { index: old_idx.id })?;
        }
        push_change(CatalogChange::DropTable { table })?;

        match section.durable.sync_point().and_then(|sp| sp.sync()) {
            Ok(_) => {}
            Err(Error::CommitOutcomeUnknown) => {
                self.poison();
                return Err(Error::CommitOutcomeUnknown);
            }
            Err(Error::Poisoned) => {
                self.poison();
                return Err(Error::Poisoned);
            }
            Err(e) => {
                self.poison();
                return Err(e);
            }
        }
        let final_ts = records
            .last()
            .expect("drop_table emits at least DropTable")
            .0;
        self.note_durable_append(&section, final_ts);
        for (_, _, rec, _) in &records {
            section.push_history(rec);
        }

        let _poison = crate::PoisonOnUnwind(&self.poisoned);
        for (ts, _, _, change) in &records {
            if let CatalogChange::DropIndex { index } = change
                && old_indexes
                    .iter()
                    .any(|idx| idx.id == *index && idx.is_ordered())
            {
                old_table_handle.sink.index_dropped(*index, *ts);
            }
        }
        let locks = self.locks.clone();
        let previous = self.publish_ddl(
            &mut section,
            final_ts,
            |next| {
                for (ts, ver, _, change) in &records {
                    match change {
                        CatalogChange::DropIndex { index } => {
                            next.catalog.add_lifecycle(crate::catalog::LifecycleEntry {
                                commit_ts: *ts,
                                version: *ver,
                                change: crate::catalog::Lifecycle::DropIndex(*index),
                            });
                        }
                        CatalogChange::DropTable { table } => {
                            next.catalog.add_lifecycle(crate::catalog::LifecycleEntry {
                                commit_ts: *ts,
                                version: *ver,
                                change: crate::catalog::Lifecycle::DropTable(*table),
                            });
                        }
                        _ => {}
                    }
                }
            },
            |section| {
                let mut failures = self
                    .builds
                    .build_failures
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for old_idx in &old_indexes {
                    failures.remove(&old_idx.id);
                    let rep = RepId::Index(old_idx.id);
                    section.sync.retire(rep);
                    if let Some(s) = self.index_state(old_idx.id) {
                        s.clear_cached_bytes();
                        section.sync.retired.push(s.rep.reset(&locks));
                    }
                }
                drop(failures);
                for (_, _, rec, _) in &records {
                    section.publish(rec, &[]);
                }
            },
        );
        drop(section);
        drop(previous);
        drop(old_table_handle);

        for old_idx in &old_indexes {
            let removed = write(&self.reps.indexes).remove(&old_idx.id);
            if let Some(shared) = removed {
                shared.rep.control().notify();
            }
            self.remove_rep(RepId::Index(old_idx.id));
            self.end_dropped_build(old_idx.id);
            self.fts.remove_index(old_idx.id, self.vfs.as_ref());
            self.json_bitmaps
                .remove_index(old_idx.id, self.vfs.as_ref());
        }
        self.lsm_env.progress.bump();
        self.reap_dropped_tables();
        self.reconcile_memory_budget();
        Ok(final_ts)
    }

    /// Reclaims table authorities, memtables, and storage tasks for dropped tables whose
    /// `DropTable` commit timestamp is at or below the current version horizon (so no active
    /// snapshot can ever read them).
    pub(crate) fn reap_dropped_tables(&self) {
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
        if self.poisoned.load(Ordering::Acquire) {
            return;
        }
        // Re-read the version horizon inside the drained section after `visible_ts` is stable.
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
            self.remove_storage_task(table);
        }
        self.reconcile_memory_budget();
    }

    /// Truncates a live table at the metadata level (auto-commit DDL): drops the old table
    /// (and its live indexes) and creates an empty replacement table with the same name, live
    /// schema, storage kind, and indexes in a single drained `CommitSection` and single WAL sync.
    ///
    /// Older snapshots continue reading the previous table incarnation undisturbed; truncating a
    /// large table is $O(1)$ in row count and never buffers per-row tombstones or fails with
    /// `TransactionTooLarge`. Returns `(new_table_id, approx_removed_rows, commit_ts)`.
    ///
    /// # Errors
    ///
    /// `UnknownTable` (also if dropped), `ForeignKeyViolation` (if another live table holds a
    /// foreign key referencing `table`), `InvalidSchema`, `Poisoned`, `CommitOutcomeUnknown`.
    pub fn truncate_table(&self, table: TableId) -> Result<(TableId, u64, Timestamp)> {
        // Estimate pre-truncate row count outside `CommitSection`: exact for small tables
        // (<= 4096 rows), O(1) metadata estimate for large tables.
        let approx_rows = {
            let ro = self.begin_read_only();
            let old_def = ro
                .catalog
                .catalog
                .table_def(ro.snapshot().catalog_version, table)?;
            let authority = ro.catalog.table(table);
            let est = authority.reader.rows_estimate();
            if est.is_some_and(|n| n > 4096) {
                est.unwrap_or(0)
            } else {
                let mut scan = authority.reader.scan(
                    ro.snapshot().read_ts,
                    crate::table::RowIdRange::all(),
                    crate::table::Projection::Columns {
                        columns: &[],
                        def: old_def,
                    },
                    &[],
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

        let Some(mut section) = self.committer_section() else {
            return Err(Error::Poisoned);
        };
        section.set_kind(anatomy::SectionKind::Ddl);
        if self.poisoned.load(Ordering::Acquire) {
            return Err(Error::Poisoned);
        }

        // Snapshot old table, old live indexes, and build remapped new table + new indexes.
        let (old_table_handle, old_indexes, new_def, new_indexes) = {
            let store = &section.catalog;
            let latest = store.catalog.latest_catalog_version();
            let old_def = store.catalog.table_def(latest, table)?.clone();
            // Reject truncating a table referenced by any other live table's foreign key
            // atomically inside `committer_section` (self-references are allowed and remapped
            // below).
            for other in store.catalog.live_tables(latest) {
                if other.id == table {
                    continue;
                }
                if let Some(fk) = other
                    .constraints
                    .foreign_keys
                    .iter()
                    .find(|fk| fk.parent_table == table)
                {
                    return Err(Error::ForeignKeyViolation {
                        table: other.name.clone(),
                        constraint: fk
                            .name
                            .clone()
                            .unwrap_or_else(|| format!("{}_fkey", other.name)),
                    });
                }
            }
            let old_handle = store.table(table).clone();
            let old_idx_ids = store.catalog.live_indexes_of(latest, table);
            let old_idx_defs: Vec<IndexDef> = old_idx_ids
                .iter()
                .map(|&id| {
                    store
                        .catalog
                        .index_def(latest, id)
                        .expect("live index exists")
                        .clone()
                })
                .collect();

            // Remap live columns of `old_def` into compact slots `0..live_len`.
            let mut slot_map: std::collections::HashMap<ColumnId, ColumnId> =
                std::collections::HashMap::new();
            let mut new_columns: Vec<ColumnDef> = Vec::new();
            for (old_cid, col_def) in old_def.live_columns() {
                let new_cid = ColumnId::new(u16::try_from(new_columns.len()).map_err(|_| {
                    Error::InvalidSchema {
                        message: "too many columns".to_owned(),
                    }
                })?);
                slot_map.insert(old_cid, new_cid);
                new_columns.push(col_def.clone());
            }
            let remap = |c: ColumnId| -> ColumnId {
                *slot_map
                    .get(&c)
                    .expect("live table key/index references live column")
            };
            let new_pk: Vec<ColumnId> = old_def.primary_key.iter().map(|&c| remap(c)).collect();
            let new_table_id =
                TableId::new(u32::try_from(store.catalog.table_count()).map_err(|_| {
                    Error::InvalidSchema {
                        message: "too many tables".to_owned(),
                    }
                })?);

            // Preserve and remap defaults (including non-NULL `ALTER TABLE ADD COLUMN` defaults
            // stored in `evolution.defaults`), `CHECK` constraints, and outgoing/self-referencing
            // foreign keys (ADR-0056).
            let mut new_default_exprs = std::collections::BTreeMap::new();
            for (&old_cid, expr_sql) in &old_def.constraints.default_exprs {
                if let Some(&new_cid) = slot_map.get(&old_cid) {
                    new_default_exprs.insert(new_cid, expr_sql.clone());
                }
            }
            for (&old_cid, default_val) in &old_def.evolution.defaults {
                if *default_val != Value::Null
                    && let Some(&new_cid) = slot_map.get(&old_cid)
                {
                    new_default_exprs
                        .entry(new_cid)
                        .or_insert_with(|| default_val.to_sql_literal());
                }
            }
            let new_foreign_keys = old_def
                .constraints
                .foreign_keys
                .iter()
                .map(|fk| {
                    let columns = fk.columns.iter().map(|&c| remap(c)).collect();
                    let (parent_table, parent_columns) = if fk.parent_table == table {
                        (
                            new_table_id,
                            fk.parent_columns.iter().map(|&c| remap(c)).collect(),
                        )
                    } else {
                        (fk.parent_table, fk.parent_columns.clone())
                    };
                    rizzdb_core::ForeignKeyConstraint {
                        name: fk.name.clone(),
                        columns,
                        parent_table,
                        parent_columns,
                        on_delete: fk.on_delete,
                        on_update: fk.on_update,
                    }
                })
                .collect();
            let new_constraints = rizzdb_core::TableConstraints {
                default_exprs: new_default_exprs,
                checks: old_def.constraints.checks.clone(),
                foreign_keys: new_foreign_keys,
            };

            let new_def = TableDef {
                id: new_table_id,
                name: old_def.name.clone(),
                columns: new_columns,
                primary_key: new_pk,
                storage: old_def.storage,
                evolution: Default::default(),
                constraints: new_constraints,
            };
            new_def.validate()?;

            let base_idx = store.catalog.indexes.len();
            let mut new_idx_defs: Vec<IndexDef> = Vec::with_capacity(old_idx_defs.len());
            for old_idx in old_idx_defs
                .iter()
                .filter(|idx| store.catalog.index_failed(latest, idx.id).is_none())
            {
                let offset = new_idx_defs.len();
                let new_idx_id = IndexId::new(u32::try_from(base_idx + offset).map_err(|_| {
                    Error::InvalidSchema {
                        message: "too many indexes".to_owned(),
                    }
                })?);
                let kind = match &old_idx.kind {
                    rizzdb_core::IndexKind::Bitmap { columns } => rizzdb_core::IndexKind::Bitmap {
                        columns: columns
                            .iter()
                            .map(|bc| BitmapColumn {
                                column: remap(bc.column),
                                bands: bc.bands.clone(),
                            })
                            .collect(),
                    },
                    rizzdb_core::IndexKind::Ordered {
                        columns,
                        desc,
                        unique,
                    } => rizzdb_core::IndexKind::Ordered {
                        columns: columns.iter().map(|&c| remap(c)).collect(),
                        desc: desc.clone(),
                        unique: *unique,
                    },
                    rizzdb_core::IndexKind::Fulltext { columns } => {
                        rizzdb_core::IndexKind::Fulltext {
                            columns: columns.iter().map(|&c| remap(c)).collect(),
                        }
                    }
                    rizzdb_core::IndexKind::JsonBitmap { column } => {
                        rizzdb_core::IndexKind::JsonBitmap {
                            column: remap(*column),
                        }
                    }
                };
                let new_idx = IndexDef {
                    id: new_idx_id,
                    name: old_idx.name.clone(),
                    table: new_table_id,
                    kind,
                };
                new_idx.validate(&new_def)?;
                new_idx_defs.push(new_idx);
            }
            (old_handle, old_idx_defs, new_def, new_idx_defs)
        };

        // Append all DDL records unsynced inside the drained CommitSection, then sync once.
        let mut records: Vec<(
            Timestamp,
            rizzdb_core::CatalogVersion,
            Record,
            CatalogChange,
        )> = Vec::new();
        let mut next_ver = section.catalog.catalog.latest_catalog_version();

        let mut push_change = |change: CatalogChange| -> Result<()> {
            next_ver = next_ver.next();
            let ts = section.durable.meta().visible_ts.next();
            let rec = Record::Catalog(CatalogRecord {
                commit_ts: ts,
                catalog_version: next_ver,
                change: change.clone(),
            });
            match section.durable.append(&rec) {
                Ok(()) => {
                    records.push((ts, next_ver, rec, change));
                    Ok(())
                }
                Err(Error::CommitOutcomeUnknown) => {
                    self.poison();
                    Err(Error::CommitOutcomeUnknown)
                }
                Err(Error::Poisoned) => {
                    self.poison();
                    Err(Error::Poisoned)
                }
                Err(e @ Error::TransactionTooLarge { .. }) => Err(e),
                Err(e) => {
                    panic!("engine bug: durable layer rejected validated truncate_table: {e}")
                }
            }
        };

        for old_idx in &old_indexes {
            push_change(CatalogChange::DropIndex { index: old_idx.id })?;
        }
        push_change(CatalogChange::DropTable { table })?;
        let create_table_idx = old_indexes.len() + 1;
        push_change(CatalogChange::CreateTable(new_def.clone()))?;
        for new_idx in &new_indexes {
            push_change(CatalogChange::CreateIndex(new_idx.clone()))?;
            if new_idx.is_ordered() {
                push_change(CatalogChange::IndexReady { index: new_idx.id })?;
            }
        }

        // Single fsync covering the entire truncate DDL sequence.
        match section.durable.sync_point().and_then(|sp| sp.sync()) {
            Ok(_) => {}
            Err(Error::CommitOutcomeUnknown) => {
                self.poison();
                return Err(Error::CommitOutcomeUnknown);
            }
            Err(Error::Poisoned) => {
                self.poison();
                return Err(Error::Poisoned);
            }
            Err(e) => {
                self.poison();
                return Err(e);
            }
        }
        let final_ts = records
            .last()
            .expect("truncate emits at least DropTable + CreateTable")
            .0;
        let create_table_ts = records[create_table_idx].0;
        self.note_durable_append(&section, final_ts);
        for (_, _, rec, _) in &records {
            section.push_history(rec);
        }

        let _poison = crate::PoisonOnUnwind(&self.poisoned);

        // Detach old ordered indexes from the old table's sink.
        for (ts, _, _, change) in &records {
            if let CatalogChange::DropIndex { index } = change
                && old_indexes
                    .iter()
                    .any(|idx| idx.id == *index && idx.is_ordered())
            {
                old_table_handle.sink.index_dropped(*index, *ts);
            }
        }

        // Build empty replacement table authority and attach empty ordered indexes immediately.
        let new_table = Self::new_authority(
            &self.config,
            &self.locks,
            &self.lsm_env,
            &new_def,
            create_table_ts,
            0,
            None,
        )
        .expect("the configuration chose the table's storage kind");
        let is_lsm = new_table.storage().is_some();
        if let Some(storage) = new_table.storage() {
            storage.start_storage();
        }
        for (ts, _, _, change) in &records {
            if let CatalogChange::CreateIndex(def) = change
                && def.is_ordered()
            {
                if let Err(e) = new_table.sink.index_added(def, &new_def, *ts) {
                    self.poisoned.store(true, Ordering::Release);
                    return Err(e);
                }
                new_table.sink.index_backfilled(def.id);
                new_table.sink.set_index_complete(def.id);
            }
        }

        // Prepare empty bitmap index representations for recreated bitmap indexes.
        let mut new_bitmap_reps: Vec<(IndexId, Arc<index::IndexShared>)> = Vec::new();
        for new_idx in &new_indexes {
            if !new_idx.bitmap_positions().is_empty() {
                let defaults: Vec<Value> = new_idx
                    .bitmap_positions()
                    .iter()
                    .map(|p| new_def.default_of(p.column).clone())
                    .collect();
                new_bitmap_reps.push((
                    new_idx.id,
                    Arc::new(index::IndexShared::new(new_idx.clone(), defaults)),
                ));
            }
        }

        // Register empty FTS and JSON-bitmap sidecars for recreated indexes before publishing.
        for new_idx in &new_indexes {
            match &new_idx.kind {
                rizzdb_core::IndexKind::Fulltext { columns } => {
                    self.fts.register(
                        new_idx.id,
                        new_def.id,
                        columns.clone(),
                        rizzdb_index::fts::FtsIndex::new(),
                        true,
                        final_ts,
                        final_ts,
                        false,
                    );
                }
                rizzdb_core::IndexKind::JsonBitmap { column } => {
                    self.json_bitmaps.register(
                        new_idx,
                        *column,
                        rizzdb_index::json_bitmap::JsonBitmapIndex::new(),
                        true,
                        final_ts,
                        final_ts,
                        false,
                    );
                }
                _ => {}
            }
        }

        let locks = self.locks.clone();
        let new_table_id = new_def.id;
        let previous = self.publish_ddl(
            &mut section,
            final_ts,
            |next| {
                for (ts, ver, _, change) in &records {
                    match change {
                        CatalogChange::DropIndex { index } => {
                            next.catalog.add_lifecycle(crate::catalog::LifecycleEntry {
                                commit_ts: *ts,
                                version: *ver,
                                change: crate::catalog::Lifecycle::DropIndex(*index),
                            });
                        }
                        CatalogChange::DropTable { table } => {
                            next.catalog.add_lifecycle(crate::catalog::LifecycleEntry {
                                commit_ts: *ts,
                                version: *ver,
                                change: crate::catalog::Lifecycle::DropTable(*table),
                            });
                        }
                        CatalogChange::CreateTable(def) => {
                            next.add_table(
                                CatalogEntry {
                                    commit_ts: *ts,
                                    version: *ver,
                                    def: def.clone(),
                                },
                                std::sync::Arc::clone(&new_table),
                            );
                        }
                        CatalogChange::CreateIndex(def) => {
                            next.catalog.add_index(IndexEntry {
                                commit_ts: *ts,
                                version: *ver,
                                def: def.clone(),
                            });
                        }
                        CatalogChange::IndexReady { index } => {
                            next.catalog.add_lifecycle(crate::catalog::LifecycleEntry {
                                commit_ts: *ts,
                                version: *ver,
                                change: crate::catalog::Lifecycle::IndexReady(*index),
                            });
                        }
                        _ => {}
                    }
                }
            },
            |section| {
                {
                    let mut failures = self
                        .builds
                        .build_failures
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    for old_idx in &old_indexes {
                        failures.remove(&old_idx.id);
                    }
                }
                for old_idx in &old_indexes {
                    let rep = RepId::Index(old_idx.id);
                    section.sync.retire(rep);
                    if let Some(s) = self.index_state(old_idx.id) {
                        s.clear_cached_bytes();
                        section.sync.retired.push(s.rep.reset(&locks));
                    }
                }
                {
                    let mut idx_map = write(&self.reps.indexes);
                    for (id, shared) in &new_bitmap_reps {
                        idx_map.insert(*id, Arc::clone(shared));
                    }
                }
                for (_, _, rec, _) in &records {
                    section.publish(rec, &[]);
                }
            },
        );
        drop(section);
        drop(previous);
        drop(old_table_handle);

        // Clean up dropped index tasks/builds/sidecars outside CommitSection.
        for old_idx in &old_indexes {
            let removed = write(&self.reps.indexes).remove(&old_idx.id);
            if let Some(shared) = removed {
                shared.rep.control().notify();
            }
            self.remove_rep(RepId::Index(old_idx.id));
            self.end_dropped_build(old_idx.id);
            self.fts.remove_index(old_idx.id, self.vfs.as_ref());
            self.json_bitmaps
                .remove_index(old_idx.id, self.vfs.as_ref());
        }
        // Start background tasks for recreated bitmap indexes and new LSM table.
        for (id, _) in &new_bitmap_reps {
            self.add_rep(RepId::Index(*id));
            self.spawn_task(RepId::Index(*id));
        }
        if is_lsm {
            self.spawn_storage_task(new_table_id);
        }
        self.lsm_env.progress.bump();
        self.reap_dropped_tables();
        self.reconcile_memory_budget();
        Ok((new_table_id, approx_rows, final_ts))
    }
}
