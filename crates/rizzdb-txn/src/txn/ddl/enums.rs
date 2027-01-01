//! Transactional DDL for user-defined `ENUM` types (`ADR-0060`, `docs/internals/sql-and-types.md`).

use std::sync::Arc;

use rizzdb_core::{
    ColumnId, EnumDef, EnumPlacement, EnumTypeId, Error, Result, TableId, make_schema_key,
    split_schema_name,
};
use rizzdb_log::CatalogChange;

use crate::catalog::{EnumEntry, Lifecycle, LifecycleEntry};
use crate::txn::{Txn, UndoEntry};

impl<'e> Txn<'e> {
    /// Stages `CREATE TYPE [schema.]name AS ENUM (labels...)` inside this transaction (`docs/internals/sql-and-types.md`).
    ///
    /// Allocates a monotonic, never-reused [`EnumTypeId`]. Rejects unknown target schemas and
    /// duplicate live enum names (ASCII case-insensitive).
    pub fn create_enum(&mut self, name: &str, labels: &[&str]) -> Result<EnumTypeId> {
        self.writable()?;
        self.enter()?;
        let (schema, local) = split_schema_name(name);
        if local.trim().is_empty() {
            return Err(Error::InvalidSchema {
                kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                message: "enum type name must not be empty".to_owned(),
            });
        }
        if !self.schema_exists(schema) {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::InvalidSchemaName,
                message: format!("schema \"{schema}\" does not exist"),
            });
        }
        let canonical = make_schema_key(schema, local);
        if self.enum_by_name(&canonical).is_some() {
            return Err(Error::InvalidSchema {
                kind: rizzdb_core::SchemaErrorKind::DuplicateObject,
                message: format!("type \"{local}\" already exists"),
            });
        }

        let record_undo = !self.state.savepoints.is_empty();
        let read_ts = self.snapshot.read_ts;
        self.check_staged_ddl_op_limit()?;
        let _ = self.ensure_staged_ddl()?;
        let next_id = EnumTypeId::new(
            self.state
                .staged_ddl
                .as_deref()
                .expect("staged initialized")
                .next_enum_id,
        );
        // Validate before mutating overlay or allocating an ID.
        let def = EnumDef::new(next_id, canonical, labels)?;
        let mark = record_undo.then(|| self.capture_ddl_mark());
        let s = self
            .state
            .staged_ddl
            .as_deref_mut()
            .expect("staged initialized");
        let next_enum = s
            .next_enum_id
            .checked_add(1)
            .ok_or_else(|| Error::InvalidSchema {
                kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                message: "enum type id space exhausted".to_owned(),
            })?;
        // Guard against wire OID overflow (`ENUM_OID_BASE + id * 2 + 1 <= i32::MAX`).
        let max_enum_id = ((i32::MAX - rizzdb_core::ENUM_OID_BASE) / 2) as u32;
        if next_id.get() >= max_enum_id {
            return Err(Error::InvalidSchema {
                kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                message: "enum wire OID space exhausted".to_owned(),
            });
        }
        let next_ver = s.version.next();
        s.version = next_ver;
        s.next_enum_id = next_enum;
        s.overlay.catalog.add_enum(EnumEntry {
            commit_ts: read_ts,
            version: next_ver,
            def: Arc::new(def.clone()),
        });
        s.ops.push(CatalogChange::CreateEnum(def));
        if let Some(m) = mark {
            self.state.undo.push(UndoEntry::Ddl(m));
        }
        Ok(next_id)
    }

    /// Stages `ALTER TYPE name ADD VALUE [IF NOT EXISTS] 'label' [{BEFORE | AFTER} 'neighbor']`
    /// inside this transaction (`docs/internals/sql-and-types.md`).
    ///
    /// Returns `Ok(true)` if the label was added, or `Ok(false)` when `if_not_exists` is `true`
    /// and the label already existed. Existing rows and indexes require no rewrite.
    pub fn alter_enum_add_value(
        &mut self,
        name: &str,
        label: &str,
        placement: EnumPlacement,
        if_not_exists: bool,
    ) -> Result<bool> {
        self.writable()?;
        self.enter()?;
        let current = self.enum_by_name(name).ok_or_else(|| Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::UndefinedObject,
            message: format!("type \"{name}\" does not exist"),
        })?;
        let (updated, added) = current.add_value(label, placement, if_not_exists)?;
        if !added {
            return Ok(false);
        }
        self.stage_alter_enum(updated)?;
        Ok(true)
    }

    /// Stages `ALTER TYPE name RENAME VALUE 'old_label' TO 'new_label'` inside this transaction
    /// (`docs/internals/sql-and-types.md`). Preserves the label's immutable `sort_order`.
    pub fn alter_enum_rename_value(
        &mut self,
        name: &str,
        old_label: &str,
        new_label: &str,
    ) -> Result<()> {
        self.writable()?;
        self.enter()?;
        let current = self.enum_by_name(name).ok_or_else(|| Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::UndefinedObject,
            message: format!("type \"{name}\" does not exist"),
        })?;
        let updated = current.rename_value(old_label, new_label)?;
        if updated == *current {
            return Ok(());
        }
        self.stage_alter_enum(updated)
    }

    /// Stages `ALTER TYPE name RENAME TO new_name` inside this transaction (`docs/internals/sql-and-types.md`).
    ///
    /// Keeps the enum in its current schema (if `new_name` is unqualified, preserves the enum's
    /// schema prefix).
    pub fn alter_enum_rename(&mut self, name: &str, new_name: &str) -> Result<()> {
        self.writable()?;
        self.enter()?;
        let current = self.enum_by_name(name).ok_or_else(|| Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::UndefinedObject,
            message: format!("type \"{name}\" does not exist"),
        })?;
        let new_local = new_name.trim();
        if new_local.is_empty() || new_local.contains('.') {
            return Err(Error::InvalidSchema {
                kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                message: format!("invalid new enum type name \"{new_name}\""),
            });
        }
        let target_key = make_schema_key(current.schema_name(), new_local);
        if target_key.eq_ignore_ascii_case(&current.name) {
            return Ok(());
        }
        if self.enum_by_name(&target_key).is_some() {
            return Err(Error::InvalidSchema {
                kind: rizzdb_core::SchemaErrorKind::DuplicateObject,
                message: format!("type \"{new_local}\" already exists"),
            });
        }
        let updated = current.renamed(target_key)?;
        self.stage_alter_enum(updated)
    }

    /// Stages `DROP TYPE [IF EXISTS] name [RESTRICT | CASCADE]` inside this transaction (`docs/internals/sql-and-types.md`).
    ///
    /// Under `RESTRICT` (`cascade == false`), fails with [`Error::DependentObjectsStillExist`]
    /// (`SQLSTATE 2BP01`) if any live table column (`Enum(id)` or `Array(Enum(id))`) or live view
    /// (`ViewDep::Enum { id }`) references the enum. Under `CASCADE`, drops dependent views and
    /// dependent non-PK table columns (and secondary indexes on them) atomically inside a
    /// savepoint before marking the enum dropped.
    pub fn drop_enum(&mut self, name: &str, if_exists: bool, cascade: bool) -> Result<bool> {
        self.writable()?;
        self.enter()?;
        let Some(current) = self.enum_by_name(name) else {
            if if_exists {
                return Ok(false);
            }
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::UndefinedObject,
                message: format!("type \"{name}\" does not exist"),
            });
        };
        let id = current.id;
        let canonical = current.name.clone();

        let dep_views = self.dependent_views_for_enum(id);
        let mut dep_cols: Vec<(TableId, String, ColumnId, String)> = Vec::new();
        for t in self.live_tables() {
            for (idx, col) in t.columns.iter().enumerate() {
                let cid = ColumnId::new(idx as u16);
                if !t.is_dropped(cid) && col.data_type.enum_type_id() == Some(id) {
                    dep_cols.push((t.id, t.name.clone(), cid, col.name.clone()));
                }
            }
        }
        if !cascade && (!dep_views.is_empty() || !dep_cols.is_empty()) {
            let detail = if let Some((_, tname, _, cname)) = dep_cols.first() {
                format!("column \"{cname}\" of table \"{tname}\" depends on type \"{canonical}\"")
            } else {
                format!("view \"{}\" depends on type \"{canonical}\"", dep_views[0])
            };
            return Err(Error::DependentObjectsStillExist {
                message: format!(
                    "cannot drop type \"{canonical}\" because other objects depend on it: {detail}"
                ),
            });
        }

        let sp = self.savepoint();
        let res = (|| -> Result<bool> {
            let mut seed_views = dep_views;
            for &(tid, _, cid, _) in &dep_cols {
                seed_views.extend(self.dependent_views_for_table(tid, Some(cid)));
            }
            let all_dep_views = self.transitive_dependent_views(seed_views);
            for v in all_dep_views.into_iter().rev() {
                let _ = self.drop_view(&v, true)?;
            }
            for &(tid, _, cid, _) in &dep_cols {
                let pk_idx = self.table_def_unguarded(tid)?.primary_key_index;
                let dep_ixs: Vec<rizzdb_core::IndexId> = self
                    .indexes_of(tid)
                    .into_iter()
                    .filter(|ix| pk_idx != Some(ix.id) && ix.referenced_columns().contains(&cid))
                    .map(|ix| ix.id)
                    .collect();
                for ix_id in dep_ixs {
                    self.drop_index(ix_id)?;
                }
            }
            for (tid, _, cid, _) in dep_cols {
                self.drop_column_with_options(tid, cid, true)?;
            }
            let record_undo = !self.state.savepoints.is_empty();
            let read_ts = self.snapshot.read_ts;
            self.check_staged_ddl_op_limit()?;
            let _ = self.ensure_staged_ddl()?;
            let mark = record_undo.then(|| self.capture_ddl_mark());
            let s = self
                .state
                .staged_ddl
                .as_deref_mut()
                .expect("staged initialized");
            let next_ver = s.version.next();
            s.version = next_ver;
            s.overlay.catalog.add_lifecycle(LifecycleEntry {
                commit_ts: read_ts,
                version: next_ver,
                change: Lifecycle::DropEnum(id),
            });
            s.ops.push(CatalogChange::DropEnum {
                id,
                name: canonical,
            });
            if let Some(m) = mark {
                self.state.undo.push(UndoEntry::Ddl(m));
            }
            Ok(true)
        })();
        match res {
            Ok(dropped) => {
                self.release_savepoint(sp);
                Ok(dropped)
            }
            Err(e) => {
                self.rollback_to(sp);
                Err(e)
            }
        }
    }

    fn stage_alter_enum(&mut self, updated: EnumDef) -> Result<()> {
        let record_undo = !self.state.savepoints.is_empty();
        let read_ts = self.snapshot.read_ts;
        self.check_staged_ddl_op_limit()?;
        let _ = self.ensure_staged_ddl()?;
        let mark = record_undo.then(|| self.capture_ddl_mark());
        let s = self
            .state
            .staged_ddl
            .as_deref_mut()
            .expect("staged initialized");
        let next_ver = s.version.next();
        s.version = next_ver;
        s.overlay.catalog.add_enum(EnumEntry {
            commit_ts: read_ts,
            version: next_ver,
            def: Arc::new(updated.clone()),
        });
        s.ops.push(CatalogChange::AlterEnum(updated));
        if let Some(m) = mark {
            self.state.undo.push(UndoEntry::Ddl(m));
        }
        Ok(())
    }
}
