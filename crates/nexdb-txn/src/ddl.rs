//! DDL (Phase 19 split of `lib.rs`): tables, projections, indexes and schema changes.

use nexdb_core::{
    BitmapColumn, ColumnDef, ColumnId, Error, IndexDef, IndexId, ProjectionDef, ProjectionId,
    Result, TableDef, TableDefInput, TableId, Timestamp, Value,
};
use nexdb_log::{CatalogChange, CatalogRecord, Record};

use crate::catalog::{CatalogEntry, CatalogSnapshot, IndexEntry, ProjectionEntry};
use crate::open::lsm_unsupported;
use crate::sync::{Arc, Ordering, write};
use crate::{EngineInner, RepId, RowStorage, anatomy, index, projection, synchronous};

impl EngineInner {
    /// Publishes a DDL commit in its drained section (Phase 21 spec, "Catalog snapshot"): the
    /// next snapshot is the section's with `change` applied (catalog vectors cloned, every
    /// `Arc<Table>` shared); the section's copy and the cell take it; `before_publish` runs
    /// (`schema_changed`, representation maps, the commit stream); then `visible_ts` is
    /// published. Returns the previous snapshot: the caller drops it after the section.
    #[must_use]
    fn publish_ddl(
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
        self.visible_ts.store(commit_ts.get(), Ordering::Release);
        previous
    }

    /// Appends a DDL record durably in a drained section (append and sync: DDL drains, ADR
    /// 0023 scope), then lets the watermarks follow the WAL. An unknown outcome poisons.
    fn ddl_append(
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
        let Some(mut section) = self.committer_section() else {
            return Err(Error::Poisoned);
        };
        section.set_kind(anatomy::SectionKind::Ddl);
        if self.poisoned.load(Ordering::Acquire) {
            return Err(Error::Poisoned);
        }
        // The section's snapshot for the id, version and name check (stable: DDL drains).
        let (def, version) = {
            let store = section.catalog.clone();
            let id = TableId::new(u32::try_from(store.catalog.table_count()).map_err(|_| {
                Error::InvalidSchema {
                    message: "too many tables".to_owned(),
                }
            })?);
            // Chosen at creation from the configuration (Phase 13b, review 13b-3.3); the
            // columnar test authority's tables stay full-state.
            // Phase 15: column-primary under `RowStorage::Column` or by name.
            let storage = if self.config.test.columnar_tables.contains(&input.name) {
                nexdb_core::TableStorage::Reference
            } else if self.config.row_storage == RowStorage::Column
                || self.config.column_primary_tables.contains(&input.name)
            {
                nexdb_core::TableStorage::Column
            } else if self.config.row_storage == RowStorage::Lsm {
                nexdb_core::TableStorage::Lsm
            } else {
                nexdb_core::TableStorage::Reference
            };
            let def = TableDef {
                id,
                name: input.name,
                columns: input.columns,
                primary_key: input.primary_key,
                storage,
                evolution: Default::default(),
            };
            def.validate()?;
            if store.catalog.tables.iter().any(|e| e.def.name == def.name) {
                return Err(Error::TableExists { name: def.name });
            }
            // A column-primary name under a reference engine, after the schema and name checks
            // (code review of Phase 15 item 2a).
            if def.storage.is_lsm() && self.config.row_storage == RowStorage::Reference {
                return Err(lsm_unsupported(&def.name));
            }
            (def, store.catalog.latest_catalog_version().next())
        };
        let id = def.id;
        let commit_ts = section.durable.meta().visible_ts.next();
        let record = CatalogRecord {
            commit_ts,
            catalog_version: version,
            change: CatalogChange::CreateTable(def.clone()),
        };
        self.ddl_append(&mut section, &Record::Catalog(record), "create_table")?;
        let published = Record::Catalog(CatalogRecord {
            commit_ts,
            catalog_version: version,
            change: CatalogChange::CreateTable(def.clone()),
        });
        section.push_history(&published);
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
        let is_lsm = table.storage.is_some();
        if let Some(storage) = &table.storage {
            storage.start_storage();
        }
        let _poison = synchronous::PoisonOnUnwind(&self.poisoned);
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
            },
            |section| {
                section.publish(&published, &[]);
            },
        );
        drop(section);
        drop(previous);
        if is_lsm {
            self.spawn_storage_task(id);
        }
        Ok((id, commit_ts))
    }

    /// Creates a column projection of a table (auto-commit DDL, ADR 0007/0012).
    pub fn create_projection(
        &self,
        name: &str,
        table: TableId,
        columns: Vec<ColumnId>,
    ) -> Result<(ProjectionId, Timestamp)> {
        let Some(mut section) = self.committer_section() else {
            return Err(Error::Poisoned);
        };
        section.set_kind(anatomy::SectionKind::Ddl);
        if self.poisoned.load(Ordering::Acquire) {
            return Err(Error::Poisoned);
        }
        let (def, version) = {
            let store = section.catalog.clone();
            let latest = store.catalog.latest_catalog_version();
            let table_def = store.catalog.table_def(latest, table)?;
            let id = ProjectionId::new(u32::try_from(store.catalog.projections.len()).map_err(
                |_| Error::InvalidSchema {
                    message: "too many projections".to_owned(),
                },
            )?);
            let def = ProjectionDef {
                id,
                name: name.to_owned(),
                table,
                columns,
            };
            def.validate(table_def)?;
            if store.catalog.projections.iter().any(|e| {
                e.def.name == def.name && !store.catalog.projection_dropped(latest, e.def.id)
            }) {
                return Err(Error::TableExists { name: def.name });
            }
            (def, latest.next())
        };
        let commit_ts = section.durable.meta().visible_ts.next();
        let record = CatalogRecord {
            commit_ts,
            catalog_version: version,
            change: CatalogChange::CreateProjection(def.clone()),
        };
        self.ddl_append(&mut section, &Record::Catalog(record), "create_projection")?;
        let id = def.id;
        let state = projection::ProjectionShared::new(
            def.clone(),
            &section
                .catalog
                .catalog
                .table_def(version, def.table)
                .cloned()
                .expect("validated table"),
        );
        let published = Record::Catalog(CatalogRecord {
            commit_ts,
            catalog_version: version,
            change: CatalogChange::CreateProjection(def.clone()),
        });
        section.push_history(&published);
        let _poison = synchronous::PoisonOnUnwind(&self.poisoned);
        let previous = self.publish_ddl(
            &mut section,
            commit_ts,
            |next| {
                next.catalog.add_projection(ProjectionEntry {
                    commit_ts,
                    version,
                    def,
                });
            },
            |section| {
                // Inserted before publication, so a snapshot that sees the projection finds it.
                write(&self.projections).insert(id, std::sync::Arc::new(state));
                section.publish(&published, &[]);
            },
        );
        drop(section);
        drop(previous);
        self.add_rep(RepId::Projection(id));
        self.spawn_task(RepId::Projection(id));
        Ok((id, commit_ts))
    }

    /// Phase 16 (ADR 0020): adds a column with a default (auto-commit DDL): rows stored before
    /// read `default` in it. Returns the new slot and the commit timestamp.
    ///
    /// # Errors
    ///
    /// `InvalidSchema` (name empty or taken among live columns, a default of another type or
    /// `Null` for a NOT NULL column), `UnknownTable`, `Unsupported` for a table of
    /// `columnar_tables`, `Poisoned`, `CommitOutcomeUnknown`.
    pub fn add_column(
        &self,
        table: TableId,
        column: ColumnDef,
        default: Value,
    ) -> Result<(ColumnId, Timestamp)> {
        let change = nexdb_core::SchemaChange::AddColumn { column, default };
        let (def, ts) = self.alter_table(table, change)?;
        let c = ColumnId::new(u16::try_from(def.columns.len() - 1).expect("slot count fits u16"));
        Ok((c, ts))
    }

    /// Phase 16: renames a live column (auto-commit DDL; running writers are not affected).
    ///
    /// # Errors
    ///
    /// As [`Self::add_column`]; `InvalidSchema` for a dropped or unknown slot.
    pub fn rename_column(&self, table: TableId, column: ColumnId, name: &str) -> Result<Timestamp> {
        let change = nexdb_core::SchemaChange::RenameColumn {
            column,
            name: name.to_owned(),
        };
        self.alter_table(table, change).map(|(_, ts)| ts)
    }

    /// Phase 16: drops a live column other than the primary key (auto-commit DDL): it reads
    /// `Null` and leaves names and `SELECT *` from the commit on; LSM compactions remove its
    /// data once no older snapshot can read it.
    ///
    /// # Errors
    ///
    /// As [`Self::rename_column`]; `ColumnInUse` if a projection or an index references it.
    pub fn drop_column(&self, table: TableId, column: ColumnId) -> Result<Timestamp> {
        self.alter_table(table, nexdb_core::SchemaChange::DropColumn { column })
            .map(|(_, ts)| ts)
    }

    /// The three DDL calls of Phase 16: validates against the latest catalog, commits the
    /// `AlterTable` record and publishes the new definition, with the table's
    /// `schema_changed` before the commit timestamp becomes visible.
    fn alter_table(
        &self,
        table: TableId,
        change: nexdb_core::SchemaChange,
    ) -> Result<(TableDef, Timestamp)> {
        let Some(mut section) = self.committer_section() else {
            return Err(Error::Poisoned);
        };
        section.set_kind(anatomy::SectionKind::Ddl);
        if self.poisoned.load(Ordering::Acquire) {
            return Err(Error::Poisoned);
        }
        let commit_ts = section.durable.meta().visible_ts.next();
        let (def, version, table_handle) = {
            let store = section.catalog.clone();
            let latest = store.catalog.latest_catalog_version();
            let current = store.catalog.table_def(latest, table)?;
            if matches!(&change, nexdb_core::SchemaChange::AddColumn { .. })
                && self.config.test.columnar_tables.contains(&current.name)
            {
                return Err(Error::Unsupported {
                    message: format!(
                        "table {:?}: ADD COLUMN on the columnar test authority",
                        current.name
                    ),
                });
            }
            if let nexdb_core::SchemaChange::DropColumn { column } = &change {
                // Phase 23: dropped representations no longer reference the column.
                let projected = store.catalog.projections.iter().any(|e| {
                    e.def.table == table
                        && e.def.columns.contains(column)
                        && !store.catalog.projection_dropped(latest, e.def.id)
                });
                let indexed = store.catalog.indexes.iter().any(|e| {
                    e.def.table == table
                        && e.def.columns().contains(column)
                        && !store.catalog.index_dropped(latest, e.def.id)
                });
                if projected || indexed {
                    return Err(Error::ColumnInUse {
                        table,
                        column: *column,
                    });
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
        let _poison = synchronous::PoisonOnUnwind(&self.poisoned);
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

    /// Creates a bitmap index on one column (auto-commit DDL, ADR 0008/0012): one unbanded
    /// position.
    pub fn create_index(
        &self,
        name: &str,
        table: TableId,
        column: ColumnId,
    ) -> Result<(IndexId, Timestamp)> {
        self.create_bitmap_index(name, table, &[BitmapColumn::plain(column)])
    }

    /// Phase 24b (exit 2): creates a bitmap index over `columns` (its positions, ADR 0033).
    ///
    /// Until the format generation and the writer carry them, an index of several positions
    /// or with a banded position is `Unsupported`, refused after the definition's checks and
    /// before anything is appended (carried rule M3).
    ///
    /// # Errors
    ///
    /// `InvalidSchema` (the index rules), `TableExists` for a taken name, `UnknownTable`,
    /// `Unsupported` as above, `Poisoned`, `CommitOutcomeUnknown`.
    pub fn create_bitmap_index(
        &self,
        name: &str,
        table: TableId,
        columns: &[BitmapColumn],
    ) -> Result<(IndexId, Timestamp)> {
        self.bitmap_index_section(name, table, columns, true)
    }

    /// **Test only** (Phase 24b, carried rule M3): creates a bitmap index over `columns`, which
    /// may be banded, **without logging it**. The index is published in the catalog at the
    /// current catalog version and `visible_ts` (no commit, no catalog record, no new version)
    /// and is built through the handover like any other. Nothing durable names it: the
    /// engine must not checkpoint, reopen or create another index afterwards (the durable
    /// catalog would disagree). Returns the index and the current `visible_ts`.
    ///
    /// # Errors
    ///
    /// As [`EngineInner::create_bitmap_index`], without the refusal of a banded position.
    /// Review of items 2–3: compiled for the crate's tests only, so no other code can publish
    /// an unlogged index.
    #[cfg(test)]
    pub(crate) fn create_bitmap_index_unlogged(
        &self,
        name: &str,
        table: TableId,
        columns: &[BitmapColumn],
    ) -> Result<(IndexId, Timestamp)> {
        self.bitmap_index_section(name, table, columns, false)
    }

    /// The drained section of a bitmap `CreateIndex` (`logged`: appended and committed; else
    /// the test-only, unlogged form).
    fn bitmap_index_section(
        &self,
        name: &str,
        table: TableId,
        columns: &[BitmapColumn],
        logged: bool,
    ) -> Result<(IndexId, Timestamp)> {
        let Some(mut section) = self.committer_section() else {
            return Err(Error::Poisoned);
        };
        section.set_kind(anatomy::SectionKind::Ddl);
        if self.poisoned.load(Ordering::Acquire) {
            return Err(Error::Poisoned);
        }
        let (def, version, default) = {
            let store = section.catalog.clone();
            let latest = store.catalog.latest_catalog_version();
            let table_def = store.catalog.table_def(latest, table)?;
            let id = IndexId::new(u32::try_from(store.catalog.indexes.len()).map_err(|_| {
                Error::InvalidSchema {
                    message: "too many indexes".to_owned(),
                }
            })?);
            let def = IndexDef {
                id,
                name: name.to_owned(),
                table,
                kind: nexdb_core::IndexKind::Bitmap {
                    columns: columns.to_vec(),
                },
            };
            def.validate(table_def)?;
            // Phase 23: a dropped index's name is free again.
            if store
                .catalog
                .indexes
                .iter()
                .any(|e| e.def.name == def.name && !store.catalog.index_dropped(latest, e.def.id))
            {
                return Err(Error::TableExists { name: def.name });
            }
            // Carried rule M3: no logged form before its format and recovery rule; the
            // unlogged test form takes any valid definition (Phase 24b items 3 and 4b).
            let supported = !logged || def.is_plain_bitmap();
            if !supported {
                return Err(Error::Unsupported {
                    message: format!(
                        "bitmap index {:?}: several columns or banded columns are not supported yet",
                        def.name
                    ),
                });
            }
            let default: Vec<Value> = def
                .bitmap_positions()
                .iter()
                .map(|p| table_def.default_of(p.column).clone())
                .collect();
            let version = if logged { latest.next() } else { latest };
            (def, version, default)
        };
        if !logged {
            let id = def.id;
            let at = section.durable.meta().visible_ts;
            let shared = index::IndexShared::new(def.clone(), default);
            let _poison = synchronous::PoisonOnUnwind(&self.poisoned);
            let mut next = (*section.catalog).clone();
            next.catalog.add_index(IndexEntry {
                commit_ts: at,
                version,
                def,
            });
            write(&self.indexes).insert(id, Arc::new(shared));
            let previous = crate::catalog::swap_for_ddl(
                &self.locks,
                &self.catalog,
                &mut section.catalog,
                next,
            );
            drop(section);
            drop(previous);
            self.add_rep(RepId::Index(id));
            self.spawn_task(RepId::Index(id));
            return Ok((id, at));
        }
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
        let _poison = synchronous::PoisonOnUnwind(&self.poisoned);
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
                write(&self.indexes).insert(id, Arc::new(shared));
                section.publish(&record, &[]);
            },
        );
        drop(section);
        drop(previous);
        self.add_rep(RepId::Index(id));
        self.spawn_task(RepId::Index(id));
        Ok((id, commit_ts))
    }

    /// Phase 23 (ADR 0030 decisions 1–2): creates ordered index `name` on `columns` of
    /// `table` and returns its id and `T0` without waiting for the build. In one drained
    /// section it attaches the index to the table's storage (`ApplySink::index_added`, which
    /// refuses a storage without ordered indexes before anything is written) and commits
    /// `CreateIndex` at `T0`; every later commit of the table writes its entries. The backfill
    /// runs as maintenance (`crate::build`); [`EngineInner::wait_index_ready`] waits for
    /// `IndexReady`. Item 7a: a unique index is `Unsupported` (item 7b adds its validation).
    ///
    /// # Errors
    ///
    /// `InvalidSchema` (the index rules), `TableExists` for a taken name, `UnknownTable`,
    /// `Unsupported` for a unique index or a storage without ordered indexes, `Poisoned`,
    /// `CommitOutcomeUnknown`.
    pub fn create_ordered_index(
        &self,
        name: &str,
        table: TableId,
        columns: Vec<ColumnId>,
        unique: bool,
    ) -> Result<(IndexId, Timestamp)> {
        let (def, table_def, commit_ts) =
            self.ordered_index_section(name, table, columns, unique, false)?;
        self.register_build(&def, &table_def, commit_ts);
        Ok((def.id, commit_ts))
    }

    /// Phase 23 item 4 (test support): creates ordered index `name` on `columns` of an
    /// **empty** table, ready at once. In one drained section it checks the table's row
    /// sequence was never allocated (one atomic load, ADR 0019: no scan), attaches the index
    /// (`ApplySink::index_added`, then `index_backfilled`: complete), commits `CreateIndex` at
    /// `T0`, then `IndexReady` at `T0 + 1`. Returns the index and `T0`.
    ///
    /// # Errors
    ///
    /// `InvalidSchema` (the index rules, a table that is not empty), `TableExists` for a taken
    /// name, `UnknownTable`, `Unsupported` for a storage without ordered indexes, `Poisoned`,
    /// `CommitOutcomeUnknown`.
    #[doc(hidden)]
    pub fn create_ordered_index_empty(
        &self,
        name: &str,
        table: TableId,
        columns: Vec<ColumnId>,
        unique: bool,
    ) -> Result<(IndexId, Timestamp)> {
        let (def, _, commit_ts) = self.ordered_index_section(name, table, columns, unique, true)?;
        self.index_ready(def.id)?;
        Ok((def.id, commit_ts))
    }

    /// The drained section of an ordered `CreateIndex` (`empty`: the test-only create, which
    /// requires a table that never allocated a row sequence and attaches the index complete).
    /// Returns the index, the table's definition at `T0` and `T0`.
    fn ordered_index_section(
        &self,
        name: &str,
        table: TableId,
        columns: Vec<ColumnId>,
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
                    kind: nexdb_core::IndexKind::Ordered { columns, unique },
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
        // Review of items 10–11 (M-1): the index joins the table's storage only after its
        // `CreateIndex` is appended (the section is drained: no commit lands in between), so
        // no flush can install a tree of a create whose append failed (a refused or unknown
        // append leaves no trace of the id outside the log; ids stay dense, the meta rules).
        let hook = self
            .create_index_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(hook) = hook {
            hook();
        }
        self.ddl_append(&mut section, &create, "create_ordered_index")?;
        section.push_history(&create);
        let _poison = synchronous::PoisonOnUnwind(&self.poisoned);
        if let Err(e) = handle.sink.index_added(&def, &table_def, commit_ts) {
            // Unreachable for a storage that supports ordered indexes; the record is in the
            // log, so the engine cannot go on without the index.
            self.poisoned.store(true, Ordering::Release);
            return Err(e);
        }
        // Review of 8, 7b, 9 (L1): the empty create's index is complete only once its
        // `CreateIndex` is durable. Before, a flush could persist `(id, Backfilled)` for an
        // undone create, and the next create, which gets the same id, would inherit it.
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

    /// Phase 23 (ADR 0030 decision 6): commits `IndexReady` for ordered index `i` in a drained
    /// section (the builder's last step). From its catalog version on, snapshots read the
    /// index. Returns its `T1`.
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
        let _poison = synchronous::PoisonOnUnwind(&self.poisoned);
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

    /// Phase 23 (ADR 0030 decision 7): drops index `i`, bitmap or ordered, in a drained
    /// section: `DropIndex` at `ts`, after which every read of it answers `NotCovered` (older
    /// snapshots included) and the automatic planner falls back. A bitmap index's writer leaves
    /// the commit section and its task stops; an ordered index leaves its table's storage
    /// (`ApplySink::index_dropped`; its tree leaves the next manifest edit) and its build, if
    /// any, ends. A drop of an ordered index moves its table's `index_version`, so in-flight
    /// writers of the table retry with `SchemaChanged`. Its files go through the retirement
    /// path once no root holds them. Returns `ts`.
    ///
    /// # Errors
    ///
    /// `UnknownIndex` (also for one dropped already), `Poisoned`, `CommitOutcomeUnknown`.
    pub fn drop_index(&self, i: IndexId) -> Result<Timestamp> {
        self.drop_representation(RepId::Index(i))
    }

    /// Phase 23 (ADR 0030 decision 7): drops projection `p` (`DropProjection`), as
    /// [`EngineInner::drop_index`] drops a bitmap index. Returns the drop's timestamp.
    ///
    /// # Errors
    ///
    /// `UnknownProjection` (also for one dropped already), `Poisoned`, `CommitOutcomeUnknown`.
    pub fn drop_projection(&self, p: ProjectionId) -> Result<Timestamp> {
        self.drop_representation(RepId::Projection(p))
    }

    fn drop_representation(&self, rep: RepId) -> Result<Timestamp> {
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
            match rep {
                RepId::Index(i) => {
                    let def = store.catalog.index_def(latest, i)?;
                    if store.catalog.index_dropped(latest, i) {
                        return Err(Error::UnknownIndex { index: i });
                    }
                    let ordered = def.is_ordered().then(|| store.table(def.table).clone());
                    (
                        latest.next(),
                        CatalogChange::DropIndex { index: i },
                        ordered,
                    )
                }
                RepId::Projection(p) => {
                    store.catalog.projection_def(latest, p)?;
                    if store.catalog.projection_dropped(latest, p) {
                        return Err(Error::UnknownProjection { projection: p });
                    }
                    (
                        latest.next(),
                        CatalogChange::DropProjection { projection: p },
                        None,
                    )
                }
            }
        };
        let commit_ts = section.durable.meta().visible_ts.next();
        let record = Record::Catalog(CatalogRecord {
            commit_ts,
            catalog_version: version,
            change,
        });
        self.ddl_append(&mut section, &record, "drop")?;
        section.push_history(&record);
        let _poison = synchronous::PoisonOnUnwind(&self.poisoned);
        if let (Some(table), RepId::Index(i)) = (&ordered, rep) {
            // Drained: no commit applies between the record and the detach.
            table.sink.index_dropped(i, commit_ts);
        }
        let lifecycle = match rep {
            RepId::Index(i) => crate::catalog::Lifecycle::DropIndex(i),
            RepId::Projection(p) => crate::catalog::Lifecycle::DropProjection(p),
        };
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
                match rep {
                    RepId::Index(i) => {
                        if let Some(s) = self.index_state(i) {
                            section.sync.retired.push(s.rep.reset(&locks));
                        }
                    }
                    RepId::Projection(p) => {
                        if let Some(s) = self.projection_state(p) {
                            section.sync.retired.push(s.rep.reset(&locks));
                        }
                    }
                }
                section.publish(&record, &[]);
            },
        );
        drop(section);
        drop(previous);
        // Outside the section: the maps, the task and the build.
        match rep {
            RepId::Index(i) => {
                write(&self.indexes).remove(&i);
            }
            RepId::Projection(p) => {
                write(&self.projections).remove(&p);
            }
        }
        self.remove_rep(rep);
        if let RepId::Index(i) = rep {
            self.end_dropped_build(i);
        }
        self.lsm_env.progress.bump();
        Ok(commit_ts)
    }
}
