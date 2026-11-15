//! DDL (Phase 19 split of `lib.rs`): tables, projections, indexes and schema changes.

use nexdb_core::{
    ColumnDef, ColumnId, Error, IndexDef, IndexId, ProjectionDef, ProjectionId, Result, TableDef,
    TableDefInput, TableId, Timestamp, Value,
};
use nexdb_log::{CatalogChange, CatalogRecord, Record};

use crate::open::lsm_unsupported;
use crate::store::{CatalogEntry, IndexEntry, ProjectionEntry, apply_ddl_and_publish};
use crate::sync::{Arc, Ordering, write};
use crate::{
    EngineInner, RepId, RowStorage, TableAuthority, anatomy, index, projection, synchronous,
};

impl EngineInner {
    /// Creates a table (auto-commit DDL).
    pub fn create_table(&self, input: TableDefInput) -> Result<(TableId, Timestamp)> {
        let Some(mut section) = self.committer_section() else {
            return Err(Error::Poisoned);
        };
        section.set_kind(anatomy::SectionKind::Ddl);
        if self.poisoned.load(Ordering::Acquire) {
            return Err(Error::Poisoned);
        }
        // One store read for the id, version and name check (the commit lock keeps them stable).
        let (def, version) = {
            let store = self.store_read();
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
        match section.durable.commit(&Record::Catalog(record)) {
            Ok(()) => {}
            Err(Error::CommitOutcomeUnknown) => {
                self.poisoned.store(true, Ordering::Release);
                return Err(Error::CommitOutcomeUnknown);
            }
            Err(e @ Error::TransactionTooLarge { .. }) => return Err(e),
            Err(e) => panic!("engine bug: durable layer rejected a validated create_table: {e}"),
        }
        let published = Record::Catalog(CatalogRecord {
            commit_ts,
            catalog_version: version,
            change: CatalogChange::CreateTable(def.clone()),
        });
        section.push_history(&published);
        let TableAuthority { authority, lsm } = Self::new_authority(
            &self.config,
            &self.locks,
            &self.lsm_env,
            &def,
            commit_ts,
            0,
            None,
        )
        .expect("the configuration chose the table's storage kind");
        let is_lsm = lsm.is_some();
        if let Some(lsm) = lsm {
            lsm.start_storage();
            self.lsm_tables
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(id, lsm);
        }
        let _poison = synchronous::PoisonOnUnwind(&self.poisoned);
        apply_ddl_and_publish(
            &self.locks,
            &self.store,
            &self.visible_ts,
            commit_ts,
            |store| {
                store.add_table(
                    CatalogEntry {
                        commit_ts,
                        version,
                        def,
                    },
                    authority,
                );
            },
            || {
                section.sync.advance(commit_ts);
                section.publish(&published);
            },
        );
        drop(section);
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
            let store = self.store_read();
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
            if store
                .catalog
                .projections
                .iter()
                .any(|e| e.def.name == def.name)
            {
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
        match section.durable.commit(&Record::Catalog(record)) {
            Ok(()) => {}
            Err(Error::CommitOutcomeUnknown) => {
                self.poisoned.store(true, Ordering::Release);
                return Err(Error::CommitOutcomeUnknown);
            }
            Err(e @ Error::TransactionTooLarge { .. }) => return Err(e),
            Err(e) => {
                panic!("engine bug: durable layer rejected a validated create_projection: {e}")
            }
        }
        let id = def.id;
        let state = projection::ProjectionShared::new(
            def.clone(),
            &self
                .store_read()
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
        apply_ddl_and_publish(
            &self.locks,
            &self.store,
            &self.visible_ts,
            commit_ts,
            |store| {
                store.catalog.add_projection(ProjectionEntry {
                    commit_ts,
                    version,
                    def,
                })
            },
            || {
                // Inserted before publication, so a snapshot that sees the projection finds it.
                write(&self.projections).insert(id, std::sync::Arc::new(state));
                section.sync.advance(commit_ts);
                section.publish(&published);
            },
        );
        drop(section);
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
        let (def, version, authority) = {
            let store = self.store_read();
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
                let projected = store
                    .catalog
                    .projections
                    .iter()
                    .any(|e| e.def.table == table && e.def.columns.contains(column));
                let indexed = store
                    .catalog
                    .indexes
                    .iter()
                    .any(|e| e.def.table == table && e.def.column == *column);
                if projected || indexed {
                    return Err(Error::ColumnInUse {
                        table,
                        column: *column,
                    });
                }
            }
            let version = latest.next();
            let def = current.evolve(&change, commit_ts, version.get())?;
            (def, version, store.authority(table).clone())
        };
        let record = Record::Catalog(CatalogRecord {
            commit_ts,
            catalog_version: version,
            change: CatalogChange::AlterTable { table, change },
        });
        match section.durable.commit(&record) {
            Ok(()) => {}
            Err(Error::CommitOutcomeUnknown) => {
                self.poisoned.store(true, Ordering::Release);
                return Err(Error::CommitOutcomeUnknown);
            }
            Err(e @ Error::TransactionTooLarge { .. }) => return Err(e),
            Err(e) => panic!("engine bug: durable layer rejected a validated alter_table: {e}"),
        }
        section.push_history(&record);
        let _poison = synchronous::PoisonOnUnwind(&self.poisoned);
        let published = def.clone();
        apply_ddl_and_publish(
            &self.locks,
            &self.store,
            &self.visible_ts,
            commit_ts,
            |store| {
                store.catalog.add_table(CatalogEntry {
                    commit_ts,
                    version,
                    def: published,
                });
            },
            || {
                authority.schema_changed(&def, commit_ts);
                section.sync.advance(commit_ts);
                section.publish(&record);
            },
        );
        drop(section);
        Ok((def, commit_ts))
    }

    /// Creates a bitmap index on one column (auto-commit DDL, ADR 0008/0012).
    pub fn create_index(
        &self,
        name: &str,
        table: TableId,
        column: ColumnId,
    ) -> Result<(IndexId, Timestamp)> {
        let Some(mut section) = self.committer_section() else {
            return Err(Error::Poisoned);
        };
        section.set_kind(anatomy::SectionKind::Ddl);
        if self.poisoned.load(Ordering::Acquire) {
            return Err(Error::Poisoned);
        }
        let (def, version, default) = {
            let store = self.store_read();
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
                column,
            };
            def.validate(table_def)?;
            if store.catalog.indexes.iter().any(|e| e.def.name == def.name) {
                return Err(Error::TableExists { name: def.name });
            }
            let default = table_def.default_of(column).clone();
            (def, latest.next(), default)
        };
        let commit_ts = section.durable.meta().visible_ts.next();
        let record = Record::Catalog(CatalogRecord {
            commit_ts,
            catalog_version: version,
            change: CatalogChange::CreateIndex(def.clone()),
        });
        match section.durable.commit(&record) {
            Ok(()) => {}
            Err(Error::CommitOutcomeUnknown) => {
                self.poisoned.store(true, Ordering::Release);
                return Err(Error::CommitOutcomeUnknown);
            }
            Err(e @ Error::TransactionTooLarge { .. }) => return Err(e),
            Err(e) => panic!("engine bug: durable layer rejected a validated create_index: {e}"),
        }
        section.push_history(&record);
        let id = def.id;
        let shared = index::IndexShared::new(def.clone(), default);
        let _poison = synchronous::PoisonOnUnwind(&self.poisoned);
        apply_ddl_and_publish(
            &self.locks,
            &self.store,
            &self.visible_ts,
            commit_ts,
            |store| {
                store.catalog.add_index(IndexEntry {
                    commit_ts,
                    version,
                    def,
                })
            },
            || {
                // Inserted before publication, so a snapshot that sees the index finds it.
                write(&self.indexes).insert(id, Arc::new(shared));
                section.sync.advance(commit_ts);
                section.publish(&record);
            },
        );
        drop(section);
        self.add_rep(RepId::Index(id));
        self.spawn_task(RepId::Index(id));
        Ok((id, commit_ts))
    }
}
