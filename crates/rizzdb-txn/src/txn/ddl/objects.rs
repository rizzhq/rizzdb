//! Transactional view, schema, sequence, and `TRUNCATE TABLE` DDL.

use super::*;

impl<'e> Txn<'e> {
    /// Stages `CREATE [OR REPLACE] VIEW` inside this transaction (`ADR-0060`).
    pub fn create_view(&mut self, def: rizzdb_core::ViewDef, or_replace: bool) -> Result<()> {
        self.writable()?;
        self.enter()?;
        if def.name.is_empty() || def.sql.trim().is_empty() {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "view name and SQL definition must be non-empty".to_owned(),
            });
        }
        let schema = def.name.schema();
        if !self.schema_exists(schema) {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::InvalidSchemaName,
                message: format!("schema \"{schema}\" does not exist"),
            });
        }
        if self.table_unguarded(&def.name).is_ok() || self.sequence_def(&def.name).is_some() {
            return Err(Error::TableExists {
                name: def.name.display_sql(),
            });
        }
        if !or_replace && self.view(&def.name).is_some() {
            return Err(Error::TableExists {
                name: def.name.display_sql(),
            });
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
        let view_name_for_comments = def.name.clone();
        let view_cols_for_comments = def.columns.clone();
        s.overlay.catalog.add_view(crate::catalog::ViewEntry {
            commit_ts: read_ts,
            version: next_ver,
            key: def.name.clone(),
            def: Some(Arc::new(def.clone())),
        });
        s.ops.push(CatalogChange::CreateView(def));
        if let Some(m) = mark {
            self.state.undo.push(UndoEntry::Ddl(m));
        }
        if or_replace {
            self.prune_replaced_view_column_comments(
                &view_name_for_comments,
                &view_cols_for_comments,
            )?;
        }
        Ok(())
    }

    /// Stages `DROP VIEW [IF EXISTS]` inside this transaction (`ADR-0060`).
    /// Returns `true` if a view was dropped, `false` if `if_exists` was set and no view existed.
    pub fn drop_view(&mut self, name: &rizzdb_core::ObjectName, if_exists: bool) -> Result<bool> {
        self.writable()?;
        self.enter()?;
        if self.view(name).is_none() {
            if self.table_unguarded(name).is_ok() {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: format!("\"{}\" is not a view", name.display_sql()),
                });
            }
            if if_exists {
                return Ok(false);
            }
            return Err(Error::UnknownTableName {
                name: name.display_sql(),
            });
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
        s.overlay.catalog.add_view(crate::catalog::ViewEntry {
            commit_ts: read_ts,
            version: next_ver,
            key: name.clone(),
            def: None,
        });
        s.ops.push(CatalogChange::DropView { name: name.clone() });
        if let Some(m) = mark {
            self.state.undo.push(UndoEntry::Ddl(m));
        }
        self.clear_view_comments(name)?;
        Ok(true)
    }

    /// Stages `CREATE SCHEMA [IF NOT EXISTS]` inside this transaction.
    pub fn create_schema(&mut self, name: &str, if_not_exists: bool) -> Result<bool> {
        self.writable()?;
        self.enter()?;
        if name.is_empty() {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "schema name must be non-empty".to_owned(),
            });
        }
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("pg_") || lower == "information_schema" {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!("unacceptable schema name \"{name}\": reserved prefix"),
            });
        }
        if self.schema_exists(name) {
            if if_not_exists {
                return Ok(false);
            }
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::DuplicateSchema,
                message: format!("schema \"{name}\" already exists"),
            });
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
        s.overlay.catalog.add_schema(crate::catalog::SchemaEntry {
            commit_ts: read_ts,
            version: next_ver,
            key: Arc::from(name),
            live: true,
        });
        s.ops.push(CatalogChange::CreateSchema {
            name: name.to_owned(),
        });
        if let Some(m) = mark {
            self.state.undo.push(UndoEntry::Ddl(m));
        }
        Ok(true)
    }

    /// Stages `DROP SCHEMA [IF EXISTS] <name> [CASCADE | RESTRICT]` inside this transaction
    /// (`docs/internals/mvcc-and-transactions.md`).
    pub fn drop_schema(&mut self, name: &str, if_exists: bool, cascade: bool) -> Result<bool> {
        self.writable()?;
        self.enter()?;
        let lower = name.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "public" | "pg_catalog" | "information_schema"
        ) || lower.starts_with("pg_")
        {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!("cannot drop system schema \"{name}\""),
            });
        }
        if !self.schema_exists(name) {
            if if_exists {
                return Ok(false);
            }
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::InvalidSchemaName,
                message: format!("schema \"{name}\" does not exist"),
            });
        }
        let tables_in_schema: Vec<TableId> = self
            .live_tables()
            .into_iter()
            .filter(|t| t.name.schema() == name)
            .map(|t| t.id)
            .collect();
        let views_in_schema: Vec<rizzdb_core::ObjectName> = self
            .live_views()
            .into_iter()
            .filter(|v| v.name.schema() == name)
            .map(|v| v.name.clone())
            .collect();
        let seqs_in_schema: Vec<(rizzdb_core::SequenceId, rizzdb_core::ObjectName)> = self
            .live_sequences()
            .into_iter()
            .filter(|sq| sq.name.schema() == name)
            .map(|sq| (sq.id, sq.name.clone()))
            .collect();
        let enums_in_schema: Vec<(rizzdb_core::EnumTypeId, rizzdb_core::ObjectName)> = self
            .live_enums()
            .into_iter()
            .filter(|en| en.schema_name() == name)
            .map(|en| (en.id, en.name.clone()))
            .collect();
        if !cascade
            && (!tables_in_schema.is_empty()
                || !views_in_schema.is_empty()
                || !seqs_in_schema.is_empty()
                || !enums_in_schema.is_empty())
        {
            return Err(Error::DependentObjectsStillExist {
                message: format!(
                    "cannot drop schema \"{name}\" because other objects depend on it; use DROP SCHEMA ... CASCADE"
                ),
            });
        }
        let sp = self.savepoint();
        let res = (|| -> Result<bool> {
            // Collect all views in this schema plus cross-schema views depending on any
            // view, table, sequence, or enum in this schema.
            let mut seed_views = views_in_schema;
            for &tid in &tables_in_schema {
                seed_views.extend(self.dependent_views_for_table(tid, None));
            }
            for &(sq_id, _) in &seqs_in_schema {
                seed_views.extend(self.dependent_views_for_sequence(sq_id));
            }
            for &(eid, _) in &enums_in_schema {
                seed_views.extend(self.dependent_views_for_enum(eid));
            }
            let all_dep_views = self.transitive_dependent_views(seed_views);
            for v in all_dep_views.into_iter().rev() {
                let _ = self.drop_view(&v, true)?;
            }
            // Drop every table in the schema with CASCADE so incoming FKs from other schemas are
            // removed atomically.
            for tid in tables_in_schema {
                self.drop_table_with_options(tid, true)?;
            }
            for (_, sq) in seqs_in_schema {
                let _ = self.drop_sequence_with_options(&sq, true, true)?;
            }
            for (_, ename) in enums_in_schema {
                let _ = self.drop_enum(&ename, true, true)?;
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
            s.overlay.catalog.add_schema(crate::catalog::SchemaEntry {
                commit_ts: read_ts,
                version: next_ver,
                key: Arc::from(name),
                live: false,
            });
            s.ops.push(CatalogChange::DropSchema {
                name: name.to_owned(),
            });
            if let Some(m) = mark {
                self.state.undo.push(UndoEntry::Ddl(m));
            }
            self.clear_schema_comment(name)?;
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

    /// Stages `CREATE SEQUENCE [IF NOT EXISTS]` inside this transaction.
    pub fn create_sequence(
        &mut self,
        def: rizzdb_core::SequenceDef,
        if_not_exists: bool,
    ) -> Result<bool> {
        Ok(self
            .create_sequence_returning_id(def, if_not_exists)?
            .is_some())
    }

    /// Stages `CREATE SEQUENCE [IF NOT EXISTS]` inside this transaction, returning the allocated
    /// staged [`rizzdb_core::SequenceId`] when created (`None` if `if_not_exists` skipped it).
    pub fn create_sequence_returning_id(
        &mut self,
        mut def: rizzdb_core::SequenceDef,
        if_not_exists: bool,
    ) -> Result<Option<rizzdb_core::SequenceId>> {
        self.writable()?;
        self.enter()?;
        def.validate()?;
        let schema = def.name.schema();
        if !self.schema_exists(schema) {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::InvalidSchemaName,
                message: format!("schema \"{schema}\" does not exist"),
            });
        }
        if self.sequence_def(&def.name).is_some()
            || self.table_unguarded(&def.name).is_ok()
            || self.view(&def.name).is_some()
        {
            if if_not_exists {
                return Ok(None);
            }
            return Err(Error::TableExists {
                name: def.name.display_sql(),
            });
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
        let seq_id = rizzdb_core::SequenceId::new(s.next_sequence_id);
        if !seq_id.is_staged() {
            return Err(Error::InvalidSchema {
                kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                message: "too many staged sequences".to_owned(),
            });
        }
        let next_seq_id =
            s.next_sequence_id
                .checked_add(1)
                .ok_or_else(|| Error::InvalidSchema {
                    kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                    message: "sequence id space exhausted".to_owned(),
                })?;
        def.id = seq_id;
        let next_ver = s.version.next();
        s.version = next_ver;
        s.next_sequence_id = next_seq_id;
        s.overlay
            .catalog
            .add_sequence(crate::catalog::SequenceEntry {
                commit_ts: read_ts,
                version: next_ver,
                id: seq_id,
                key: def.name.clone(),
                def: Some(Arc::new(def.clone())),
                value_only: false,
            });
        s.ops.push(CatalogChange::CreateSequence(def));
        if let Some(m) = mark {
            self.state.undo.push(UndoEntry::Ddl(m));
        }
        Ok(Some(seq_id))
    }

    /// Stages a metadata-only `ALTER SEQUENCE` inside this transaction, preserving any committed
    /// non-transactional `nextval`/`setval` advances.
    pub fn alter_sequence(&mut self, def: rizzdb_core::SequenceDef) -> Result<()> {
        self.alter_sequence_with_restart(def, false)
    }

    /// Stages `ALTER SEQUENCE` inside this transaction.
    ///
    /// When `restarted` is `false`, `(last_value, is_called)` is seeded from any prior
    /// transaction-local override or the latest committed catalog value so prior non-transactional
    /// `nextval`/`setval` advances are never rewound, and commit-time rebase preserves any further
    /// concurrent advances. When `restarted` is `true` (`ALTER SEQUENCE ... RESTART`), `def`'s
    /// `(last_value, is_called)` is authoritative.
    pub fn alter_sequence_with_restart(
        &mut self,
        mut def: rizzdb_core::SequenceDef,
        restarted: bool,
    ) -> Result<()> {
        self.writable()?;
        self.enter()?;
        let Some(existing) = self.sequence_def(&def.name) else {
            return Err(Error::UnknownTableName {
                name: def.name.display_sql(),
            });
        };
        def.id = existing.id;

        // If this ALTER does not explicitly RESTART an existing committed sequence (and the
        // sequence was not already explicitly restarted earlier in this transaction), seed
        // `(last_value, is_called)` from the newest committed state unless a local override is
        // already active so neither intra-transaction nor pre-ALTER `nextval`/`setval` advances
        // are ever rewound.
        let (already_restarted, already_locally_advanced) = self
            .state
            .staged_ddl
            .as_deref()
            .map_or((false, false), |s| {
                (
                    s.staged_seq_restarted.contains(&def.id),
                    s.staged_seq_locally_advanced.contains(&def.id),
                )
            });
        let mut live_seeded_ver: Option<rizzdb_core::CatalogVersion> = None;
        let mut absorbed_local_override = false;
        if !restarted && !def.id.is_staged() && !already_restarted {
            let local_override = self.state.staged_ddl.as_deref().and_then(|s| {
                s.staged_seq_overrides
                    .lock()
                    .ok()
                    .and_then(|g| g.get(&def.name).cloned())
            });
            if let Some(ov) = local_override {
                def.last_value = ov.last_value;
                def.is_called = ov.is_called;
                absorbed_local_override = true;
            } else if !already_locally_advanced {
                let live_snap = self.engine.catalog.load(&self.engine.locks);
                let live_ver = live_snap.catalog.latest_catalog_version();
                if let Some(live) = live_snap.catalog.sequence_by_id(live_ver, def.id) {
                    def.last_value = live.last_value;
                    def.is_called = live.is_called;
                    live_seeded_ver = Some(live_ver);
                }
            }
        }
        def.validate()?;

        let record_undo = !self.state.savepoints.is_empty();
        let read_ts = self.snapshot.read_ts;
        self.check_staged_ddl_op_limit()?;
        let _ = self.ensure_staged_ddl()?;
        let mut mark = record_undo.then(|| self.capture_ddl_mark());
        let s = self
            .state
            .staged_ddl
            .as_deref_mut()
            .expect("staged initialized");
        let next_ver = s.version.next();
        s.version = next_ver;
        let removed_override = s
            .staged_seq_overrides
            .lock()
            .ok()
            .and_then(|mut guard| guard.remove(&def.name));
        let had_override = removed_override.is_some();
        if let Some(prev) = removed_override
            && let Some(m) = mark.as_mut()
        {
            m.removed_seq_overrides.push((def.name.clone(), prev));
        }
        if restarted && s.staged_seq_restarted.insert(def.id) {
            if let Some(m) = mark.as_mut() {
                m.added_restarted_seq = Some(def.id);
            }
        } else {
            if !restarted
                && !def.id.is_staged()
                && !already_restarted
                && (absorbed_local_override || had_override)
                && s.staged_seq_locally_advanced.insert(def.id)
                && let Some(m) = mark.as_mut()
            {
                m.added_locally_advanced_seq = Some(def.id);
            }
            if let Some(ver) = live_seeded_ver {
                let prev = s.staged_seq_seeded_ver.insert(def.id, ver);
                if let Some(m) = mark.as_mut() {
                    m.prev_seq_seeded_ver = Some((def.id, prev));
                }
            }
        }
        s.overlay
            .catalog
            .add_sequence(crate::catalog::SequenceEntry {
                commit_ts: read_ts,
                version: next_ver,
                id: def.id,
                key: def.name.clone(),
                def: Some(Arc::new(def.clone())),
                value_only: false,
            });
        s.ops.push(CatalogChange::AlterSequence(def));
        if let Some(m) = mark {
            self.state.undo.push(UndoEntry::Ddl(m));
        }
        Ok(())
    }

    /// Stages `DROP SEQUENCE [IF EXISTS]` (`RESTRICT`) inside this transaction.
    pub fn drop_sequence(
        &mut self,
        name: &rizzdb_core::ObjectName,
        if_exists: bool,
    ) -> Result<bool> {
        self.drop_sequence_with_options(name, if_exists, false)
    }

    /// Stages `DROP SEQUENCE [IF EXISTS] ... [CASCADE | RESTRICT]` inside this transaction
    /// (`docs/internals/mvcc-and-transactions.md`).
    ///
    /// Internal sequences backing a live `GENERATED ... AS IDENTITY` column cannot be dropped
    /// directly even with `CASCADE`. For `SERIAL`/standalone sequences, `RESTRICT` fails with
    /// `2BP01` if any live table column owns the sequence or references it in its `DEFAULT`
    /// expression, or if any live view depends on it; `CASCADE` clears referencing column defaults
    /// and drops transitive dependent views atomically.
    pub fn drop_sequence_with_options(
        &mut self,
        name: &rizzdb_core::ObjectName,
        if_exists: bool,
        cascade: bool,
    ) -> Result<bool> {
        self.writable()?;
        self.enter()?;
        let Some(seq_def) = self.sequence_def(name) else {
            if self.table_unguarded(name).is_ok() || self.view(name).is_some() {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::WrongObjectType,
                    message: format!("\"{}\" is not a sequence", name.display_sql()),
                });
            }
            if if_exists {
                return Ok(false);
            }
            return Err(Error::UnknownTableName {
                name: name.display_sql(),
            });
        };
        let seq_id = seq_def.id;
        let canonical = seq_def.name.clone();
        // Read-only check: identity ownership, SERIAL ownership, column DEFAULT refs, and views.
        let live_tables = self.live_tables();
        let mut owned_live_col: Option<(rizzdb_core::ObjectName, String)> = None;
        let mut default_refs: Vec<(TableId, ColumnId, rizzdb_core::ObjectName, String)> =
            Vec::new();
        for t in &live_tables {
            for (cid, col) in t.live_columns() {
                if seq_def.is_owned_by(t.id, cid, &t.name, &col.name) {
                    if seq_def.identity.is_some() {
                        return Err(Error::DependentObjectsStillExist {
                            message: format!(
                                "cannot drop sequence \"{canonical}\" because column \"{}\" of table \"{}\" requires it",
                                col.name, t.name
                            ),
                        });
                    }
                    owned_live_col = Some((t.name.clone(), col.name.clone()));
                }
                if let Some(expr) = t.constraints.default_exprs.get(&cid)
                    && expr.references_sequence(seq_id)
                {
                    default_refs.push((t.id, cid, t.name.clone(), col.name.clone()));
                }
            }
        }
        let dep_views = self.transitive_dependent_views(self.dependent_views_for_sequence(seq_id));
        if !cascade {
            if let Some((tname, cname)) = &owned_live_col {
                return Err(Error::DependentObjectsStillExist {
                    message: format!(
                        "cannot drop sequence \"{canonical}\" because column \"{cname}\" of table \"{tname}\" depends on it; use DROP SEQUENCE ... CASCADE"
                    ),
                });
            }
            if let Some((_, _, tname, cname)) = default_refs.first() {
                return Err(Error::DependentObjectsStillExist {
                    message: format!(
                        "cannot drop sequence \"{canonical}\" because default value for column \"{cname}\" of table \"{tname}\" depends on it; use DROP SEQUENCE ... CASCADE"
                    ),
                });
            }
            if let Some(vname) = dep_views.first() {
                return Err(Error::DependentObjectsStillExist {
                    message: format!(
                        "cannot drop sequence \"{canonical}\" because view \"{vname}\" depends on it; use DROP SEQUENCE ... CASCADE"
                    ),
                });
            }
        }
        let sp = self.savepoint();
        let res = (|| -> Result<bool> {
            if cascade {
                for vname in dep_views.into_iter().rev() {
                    let _ = self.drop_view(&vname, true)?;
                }
                for (tid, cid, _, _) in default_refs {
                    let _ = self
                        .stage_alter_table(tid, SchemaChange::DropColumnDefault { column: cid })?;
                }
            }
            self.drop_sequence_raw(seq_id, &canonical)?;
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

    /// Unconditionally stages dropping an existing sequence (used by `drop_sequence_with_options`
    /// after dependency handling and by `drop_column` when dropping an owning column).
    pub(super) fn drop_sequence_raw(
        &mut self,
        id: rizzdb_core::SequenceId,
        name: &rizzdb_core::ObjectName,
    ) -> Result<()> {
        let record_undo = !self.state.savepoints.is_empty();
        let read_ts = self.snapshot.read_ts;
        self.check_staged_ddl_op_limit()?;
        let _ = self.ensure_staged_ddl()?;
        let mut mark = record_undo.then(|| self.capture_ddl_mark());
        let s = self
            .state
            .staged_ddl
            .as_deref_mut()
            .expect("staged initialized");
        let next_ver = s.version.next();
        s.version = next_ver;
        if let Ok(mut guard) = s.staged_seq_overrides.lock()
            && let Some(prev) = guard.remove(name)
            && let Some(m) = mark.as_mut()
        {
            m.removed_seq_overrides.push((name.clone(), prev));
        }
        s.overlay
            .catalog
            .add_sequence(crate::catalog::SequenceEntry {
                commit_ts: read_ts,
                version: next_ver,
                id,
                key: name.clone(),
                def: None,
                value_only: false,
            });
        s.ops.push(CatalogChange::DropSequence {
            id,
            name: name.clone(),
        });
        if let Some(m) = mark {
            self.state.undo.push(UndoEntry::Ddl(m));
        }
        Ok(())
    }

    /// Resets every sequence owned by `table_name` back to `(start_value, is_called = false)`
    /// for `TRUNCATE ... RESTART IDENTITY`.
    pub fn restart_owned_sequences(&mut self, table_name: &rizzdb_core::ObjectName) -> Result<()> {
        if let Ok(tid) = self.table(table_name) {
            return self.restart_owned_sequences_for_table(tid);
        }
        let owned: Vec<rizzdb_core::SequenceDef> = self
            .live_sequences()
            .into_iter()
            .filter(|seq| {
                seq.owned_by
                    .as_ref()
                    .is_some_and(|(tbl, _)| tbl == table_name)
            })
            .map(|seq| {
                let mut reset = (*seq).clone();
                reset.last_value = reset.start_value;
                reset.is_called = false;
                reset
            })
            .collect();
        for seq in owned {
            self.alter_sequence_with_restart(seq, true)?;
        }
        Ok(())
    }

    /// Resets every sequence owned by `table` back to `(start_value, is_called = false)`
    /// for `TRUNCATE ... RESTART IDENTITY` (`docs/internals/mvcc-and-transactions.md`).
    pub fn restart_owned_sequences_for_table(&mut self, table: TableId) -> Result<()> {
        let table_name = self.table_def(table)?.name.clone();
        let owned: Vec<rizzdb_core::SequenceDef> = self
            .live_sequences()
            .into_iter()
            .filter(|seq| seq.is_owned_by_table(table, &table_name))
            .map(|seq| {
                let mut reset = (*seq).clone();
                reset.last_value = reset.start_value;
                reset.is_called = false;
                reset
            })
            .collect();
        for seq in owned {
            self.alter_sequence_with_restart(seq, true)?;
        }
        Ok(())
    }

    /// Stages metadata-level `TRUNCATE TABLE` (`RESTRICT`) inside this transaction (`ADR-0060`):
    /// atomically drops `table` and its live indexes, creates an empty replacement table with
    /// compacted live columns, and remaps dependent view/sequence IDs (`docs/internals/mvcc-and-transactions.md`). Returns the
    /// replacement [`TableId`].
    pub fn truncate_table(&mut self, table: TableId) -> Result<TableId> {
        let pairs = self.truncate_tables(&[table], false)?;
        Ok(pairs[0].1)
    }

    /// Stages metadata-level `TRUNCATE TABLE ... [CASCADE | RESTRICT]` inside this transaction
    /// (`ADR-0060`, `docs/internals/mvcc-and-transactions.md`).
    ///
    /// With `cascade == false`, refuses with `ForeignKeyViolation` if any live table outside
    /// `targets` holds an FK referencing any table in `targets`. With `cascade == true`, computes
    /// the full transitive FK closure and atomically truncates every table in the closure,
    /// remapping closure-internal FKs, persisted `ViewDef.deps`, and `SequenceDef.owned_by_id` to
    /// the replacement `(TableId, ColumnId)` pairs.
    ///
    /// Returns `(old_table_id, new_table_id)` pairs for every truncated table in the closure.
    pub fn truncate_tables(
        &mut self,
        targets: &[TableId],
        cascade: bool,
    ) -> Result<Vec<(TableId, TableId)>> {
        self.writable()?;
        self.enter()?;
        let sp = self.savepoint();
        match self.truncate_tables_inner(targets, cascade) {
            Ok(pairs) => {
                self.release_savepoint(sp);
                Ok(pairs)
            }
            Err(e) => {
                self.rollback_to(sp);
                Err(e)
            }
        }
    }

    pub(super) fn truncate_tables_inner(
        &mut self,
        targets: &[TableId],
        cascade: bool,
    ) -> Result<Vec<(TableId, TableId)>> {
        self.writable()?;
        self.enter()?;
        struct TruncatePlan {
            old_table: TableId,
            old_name: rizzdb_core::ObjectName,
            old_indexes: Vec<IndexDef>,
            new_def: TableDef,
            new_indexes: Vec<IndexDef>,
            slot_map: FxMap<ColumnId, ColumnId>,
        }

        let (plans, next_table_after, next_index_after) = {
            let store = self.catalog_view();
            let ver = self.effective_catalog_version();
            let all_live = store.catalog.live_tables(ver);

            // Deduplicate targets and verify all exist.
            let mut closure: Vec<TableId> = Vec::new();
            let mut closure_set: rizzdb_core::FxSet<TableId> = rizzdb_core::FxSet::new();
            for &t in targets {
                let _ = store.catalog.table_def(ver, t)?;
                if closure_set.insert(t) {
                    closure.push(t);
                }
            }
            if cascade {
                // Transitive FK closure: add every live table holding an FK to any table in `closure`.
                let mut i = 0usize;
                while i < closure.len() {
                    let parent = closure[i];
                    i += 1;
                    for other in &all_live {
                        if !closure_set.contains(&other.id)
                            && other
                                .constraints
                                .foreign_keys
                                .iter()
                                .any(|fk| fk.parent_table == parent)
                        {
                            closure_set.insert(other.id);
                            closure.push(other.id);
                        }
                    }
                }
            } else {
                for other in &all_live {
                    if closure_set.contains(&other.id) {
                        continue;
                    }
                    if let Some(fk) = other
                        .constraints
                        .foreign_keys
                        .iter()
                        .find(|fk| closure_set.contains(&fk.parent_table))
                    {
                        let fk_name = other.effective_fk_name(fk);
                        return Err(Error::Unsupported {
                            message: format!(
                                "cannot truncate a table referenced in a foreign key constraint (table \"{}\", constraint \"{fk_name}\")",
                                other.name
                            ),
                        });
                    }
                }
            }

            // Pre-allocate replacement TableIds and column slot maps for every table in closure
            // so FKs between truncated tables can remap both ends atomically.
            let mut next_tid = self.next_staged_table_id();
            let mut next_idx = self.next_staged_index_id() as usize;

            let mut old_defs: Vec<TableDef> = Vec::with_capacity(closure.len());
            let mut new_tids: FxMap<TableId, TableId> = FxMap::with_capacity(closure.len());
            let mut slot_maps: FxMap<TableId, FxMap<ColumnId, ColumnId>> =
                FxMap::with_capacity(closure.len());
            let mut new_cols_by_table: FxMap<TableId, Vec<ColumnDef>> =
                FxMap::with_capacity(closure.len());

            for &old_tid in &closure {
                let old_def = store.catalog.table_def(ver, old_tid)?.clone();
                let mut slot_map: FxMap<ColumnId, ColumnId> = FxMap::new();
                let mut new_columns: Vec<ColumnDef> = Vec::new();
                for (old_cid, col_def) in old_def.live_columns() {
                    let new_cid =
                        ColumnId::new(u16::try_from(new_columns.len()).map_err(|_| {
                            Error::InvalidSchema {
                                kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                                message: "too many columns".to_owned(),
                            }
                        })?);
                    slot_map.insert(old_cid, new_cid);
                    new_columns.push(col_def.clone());
                }
                let new_table_id = TableId::new(next_tid);
                if !new_table_id.is_staged() {
                    return Err(Error::InvalidSchema {
                        kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                        message: "too many tables".to_owned(),
                    });
                }
                next_tid = next_tid
                    .checked_add(1)
                    .ok_or_else(|| Error::InvalidSchema {
                        kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                        message: "too many tables".to_owned(),
                    })?;
                new_tids.insert(old_tid, new_table_id);
                slot_maps.insert(old_tid, slot_map);
                new_cols_by_table.insert(old_tid, new_columns);
                old_defs.push(old_def);
            }

            let mut plans: Vec<TruncatePlan> = Vec::with_capacity(old_defs.len());
            for old_def in old_defs {
                let old_tid = old_def.id;
                let new_table_id = new_tids[&old_tid];
                let slot_map = &slot_maps[&old_tid];
                let remap = |c: ColumnId| -> ColumnId {
                    *slot_map
                        .get(&c)
                        .expect("live table key/index references live column")
                };
                let old_idx_ids = store.catalog.live_indexes_of(ver, old_tid);
                let old_idx_defs: Vec<IndexDef> = old_idx_ids
                    .iter()
                    .map(|&id| {
                        store
                            .catalog
                            .index_def(ver, id)
                            .expect("live index exists")
                            .clone()
                    })
                    .collect();
                let new_pk: Vec<ColumnId> = old_def.primary_key.iter().map(|&c| remap(c)).collect();
                let mut col_remap: Vec<Option<ColumnId>> = vec![None; old_def.columns.len()];
                for (&old_c, &new_c) in slot_map {
                    if let Some(slot) = col_remap.get_mut(old_c.index()) {
                        *slot = Some(new_c);
                    }
                }
                let mut new_default_exprs = std::collections::BTreeMap::new();
                for (&old_cid, expr) in &old_def.constraints.default_exprs {
                    if let Some(&new_cid) = slot_map.get(&old_cid) {
                        new_default_exprs.insert(new_cid, expr.clone());
                    }
                }
                for (&old_cid, default_val) in &old_def.evolution.defaults {
                    if *default_val != Value::Null
                        && !old_def.constraints.dropped_defaults.contains(&old_cid)
                        && let Some(&new_cid) = slot_map.get(&old_cid)
                    {
                        new_default_exprs.entry(new_cid).or_insert_with(|| {
                            rizzdb_core::CatalogExpr::Literal(default_val.clone())
                        });
                    }
                }
                let new_checks = old_def
                    .constraints
                    .checks
                    .iter()
                    .map(|ck| {
                        Ok(rizzdb_core::CheckConstraint {
                            name: ck.name.clone(),
                            expr: ck.expr.remap_columns(&col_remap).ok_or_else(|| {
                                Error::InvalidSchema {
                                    kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                                    message: "CHECK constraint references dropped column"
                                        .to_owned(),
                                }
                            })?,
                            validated: ck.validated,
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                let new_foreign_keys = old_def
                    .constraints
                    .foreign_keys
                    .iter()
                    .map(|fk| {
                        let columns = fk.columns.iter().map(|&c| remap(c)).collect();
                        let (parent_table, parent_columns) = if let Some(&new_parent) =
                            new_tids.get(&fk.parent_table)
                        {
                            let pmap = &slot_maps[&fk.parent_table];
                            (
                                new_parent,
                                fk.parent_columns
                                    .iter()
                                    .map(|&c| {
                                        *pmap.get(&c).expect("FK parent column is a live column")
                                    })
                                    .collect(),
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
                            validated: fk.validated,
                        }
                    })
                    .collect();
                let mut new_type_bounds = std::collections::BTreeMap::new();
                for (&old_cid, &bound) in &old_def.constraints.type_bounds {
                    if let Some(&new_cid) = slot_map.get(&old_cid) {
                        new_type_bounds.insert(new_cid, bound);
                    }
                }
                let new_constraints = TableConstraints {
                    default_exprs: new_default_exprs,
                    checks: new_checks,
                    foreign_keys: new_foreign_keys,
                    type_bounds: new_type_bounds,
                    dropped_defaults: std::collections::BTreeSet::new(),
                };
                let live_old_idxs: Vec<&IndexDef> = old_idx_defs
                    .iter()
                    .filter(|idx| store.catalog.index_failed(ver, idx.id).is_none())
                    .collect();
                let ordered_old_idxs: Vec<&IndexDef> =
                    if let Some(old_pk_id) = old_def.primary_key_index {
                        let mut v = Vec::with_capacity(live_old_idxs.len());
                        if let Some(&pk_ix) = live_old_idxs.iter().find(|ix| ix.id == old_pk_id) {
                            v.push(pk_ix);
                        }
                        v.extend(live_old_idxs.into_iter().filter(|ix| ix.id != old_pk_id));
                        v
                    } else {
                        live_old_idxs
                    };
                let base_idx = next_idx;
                let new_pk_index_id = if new_pk.is_empty() {
                    None
                } else {
                    Some(IndexId::new(u32::try_from(base_idx).map_err(|_| {
                        Error::InvalidSchema {
                            kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                            message: "too many indexes".to_owned(),
                        }
                    })?))
                };
                let new_columns = new_cols_by_table.remove(&old_tid).expect("columns built");
                let new_def = TableDef {
                    id: new_table_id,
                    name: old_def.name.clone(),
                    columns: new_columns,
                    primary_key: new_pk,
                    primary_key_index: new_pk_index_id,
                    storage: old_def.storage,
                    evolution: Default::default(),
                    constraints: new_constraints,
                };
                new_def.validate()?;
                let mut new_idx_defs: Vec<IndexDef> = Vec::with_capacity(ordered_old_idxs.len());
                for old_idx in ordered_old_idxs {
                    let offset = new_idx_defs.len();
                    let new_idx_id =
                        IndexId::new(u32::try_from(base_idx + offset).map_err(|_| {
                            Error::InvalidSchema {
                                kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                                message: "too many indexes".to_owned(),
                            }
                        })?);
                    let kind = match &old_idx.kind {
                        IndexKind::Bitmap { columns } => IndexKind::Bitmap {
                            columns: columns
                                .iter()
                                .map(|bc| rizzdb_core::BitmapColumn {
                                    column: remap(bc.column),
                                    bands: bc.bands.clone(),
                                })
                                .collect(),
                        },
                        IndexKind::Ordered {
                            keys,
                            desc,
                            unique,
                            predicate,
                        } => IndexKind::Ordered {
                            keys: keys
                                .iter()
                                .map(|k| {
                                    k.remap_columns(&col_remap)
                                        .expect("ordered index key column is live")
                                })
                                .collect(),
                            desc: desc.clone(),
                            unique: *unique,
                            predicate: predicate.as_ref().map(|p| {
                                p.remap_columns(&col_remap)
                                    .expect("ordered index predicate column is live")
                            }),
                        },
                        IndexKind::Fulltext { columns } => IndexKind::Fulltext {
                            columns: columns.iter().map(|&c| remap(c)).collect(),
                        },
                        IndexKind::JsonBitmap { column } => IndexKind::JsonBitmap {
                            column: remap(*column),
                        },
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
                next_idx += new_idx_defs.len();
                plans.push(TruncatePlan {
                    old_table: old_tid,
                    old_name: old_def.name.clone(),
                    old_indexes: old_idx_defs,
                    new_def,
                    new_indexes: new_idx_defs,
                    slot_map: slot_map.clone(),
                });
            }
            (
                plans,
                next_tid,
                u32::try_from(next_idx).map_err(|_| Error::InvalidSchema {
                    kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                    message: "too many indexes".to_owned(),
                })?,
            )
        };

        // Discard any uncommitted writes / own_keys / indexes buffered for each truncated table.
        for plan in &plans {
            self.discard_uncommitted_table_writes(plan.old_table)?;
        }

        // Build ephemeral tables before staging catalog ops.
        let mut ephemerals: Vec<Arc<Table>> = Vec::with_capacity(plans.len());
        for plan in &plans {
            let ephemeral = Arc::new(Table::new(
                plan.new_def.id,
                Arc::new(crate::table::EphemeralTable::new(
                    &plan.new_def,
                    self.snapshot.read_ts,
                )),
                None,
            ));
            for idx_def in &plan.new_indexes {
                if idx_def.is_ordered() {
                    ephemeral
                        .sink
                        .index_added(idx_def, &plan.new_def, self.snapshot.read_ts)?;
                    ephemeral.sink.index_backfilled(idx_def.id);
                    ephemeral.sink.set_index_complete(idx_def.id);
                }
            }
            ephemerals.push(ephemeral);
        }

        let pairs: Vec<(TableId, TableId)> =
            plans.iter().map(|p| (p.old_table, p.new_def.id)).collect();
        let comment_remaps: Vec<_> = plans
            .iter()
            .map(|p| {
                (
                    p.old_table,
                    p.new_def.id,
                    p.slot_map.clone(),
                    Self::build_index_id_remap(&p.old_indexes, &p.new_indexes),
                )
            })
            .collect();
        let remap_lookup: FxMap<
            TableId,
            (TableId, FxMap<ColumnId, ColumnId>, rizzdb_core::ObjectName),
        > = plans
            .iter()
            .map(|p| {
                (
                    p.old_table,
                    (p.new_def.id, p.slot_map.clone(), p.old_name.clone()),
                )
            })
            .collect();

        let record_undo = !self.state.savepoints.is_empty();
        let read_ts = self.snapshot.read_ts;
        self.check_staged_ddl_op_limit()?;
        let _ = self.ensure_staged_ddl()?;
        let mut mark = record_undo.then(|| self.capture_ddl_mark());
        {
            let s = self
                .state
                .staged_ddl
                .as_deref_mut()
                .expect("staged initialized");
            let next_ver = s.version.next();
            s.version = next_ver;
            s.next_table_id = next_table_after;
            s.next_index_id = next_index_after;

            // Drop all old indexes and old tables first.
            for plan in &plans {
                for old_idx in &plan.old_indexes {
                    s.overlay.catalog.add_lifecycle(LifecycleEntry {
                        commit_ts: read_ts,
                        version: next_ver,
                        change: Lifecycle::DropIndex(old_idx.id),
                    });
                    s.ops.push(CatalogChange::DropIndex { index: old_idx.id });
                }
                s.overlay.catalog.add_lifecycle(LifecycleEntry {
                    commit_ts: read_ts,
                    version: next_ver,
                    change: Lifecycle::DropTable(plan.old_table),
                });
                s.ops.push(CatalogChange::DropTable {
                    table: plan.old_table,
                });
            }

            // Create all replacement tables and indexes.
            for (plan, ephemeral) in plans.into_iter().zip(ephemerals) {
                let new_table_id = plan.new_def.id;
                s.created_tables.insert(new_table_id);
                if let Some(m) = mark.as_mut() {
                    m.added_created_tables.push(new_table_id);
                }
                s.overlay.add_table(
                    CatalogEntry {
                        commit_ts: read_ts,
                        version: next_ver,
                        def: std::sync::Arc::new(plan.new_def.clone()),
                    },
                    ephemeral,
                );
                let mut new_indexes_iter = plan.new_indexes.into_iter();
                if plan.new_def.primary_key_index.is_some() {
                    let pk_idx = new_indexes_iter
                        .next()
                        .expect("keyed table remaps its primary key index first");
                    let pk_idx_id = pk_idx.id;
                    s.overlay.catalog.add_index(IndexEntry {
                        commit_ts: read_ts,
                        version: next_ver,
                        def: pk_idx.clone(),
                    });
                    s.overlay.catalog.add_lifecycle(LifecycleEntry {
                        commit_ts: read_ts,
                        version: next_ver,
                        change: Lifecycle::IndexReady(pk_idx_id),
                    });
                    s.ops.push(CatalogChange::CreateTableWithIndexes {
                        table: plan.new_def,
                        indexes: vec![pk_idx],
                    });
                } else {
                    s.ops.push(CatalogChange::CreateTable(plan.new_def));
                }
                for new_idx in new_indexes_iter {
                    let new_idx_id = new_idx.id;
                    let is_ordered = new_idx.is_ordered();
                    s.overlay.catalog.add_index(IndexEntry {
                        commit_ts: read_ts,
                        version: next_ver,
                        def: new_idx.clone(),
                    });
                    s.ops.push(CatalogChange::CreateIndex(new_idx));
                    if is_ordered {
                        s.overlay.catalog.add_lifecycle(LifecycleEntry {
                            commit_ts: read_ts,
                            version: next_ver,
                            change: Lifecycle::IndexReady(new_idx_id),
                        });
                        s.ops.push(CatalogChange::IndexReady { index: new_idx_id });
                    }
                }
            }
        }
        if let Some(m) = mark {
            self.state.undo.push(UndoEntry::Ddl(m));
        }

        // Remap persisted ViewDef.deps referencing any truncated (old_tid, old_cid) to
        // (new_tid, new_cid) so view dependency tracking survives TRUNCATE (docs/internals/mvcc-and-transactions.md).
        let views_to_remap: Vec<rizzdb_core::ViewDef> = self
            .live_views()
            .into_iter()
            .filter_map(|v| {
                let mut changed = false;
                let mut updated = (*v).clone();
                for dep in &mut updated.deps {
                    if let rizzdb_core::ViewDep::Table {
                        table_id,
                        column_id,
                    } = dep
                        && let Some((new_tid, smap, _)) = remap_lookup.get(table_id)
                    {
                        *table_id = *new_tid;
                        if let Some(cid) = column_id
                            && let Some(&new_cid) = smap.get(cid)
                        {
                            *cid = new_cid;
                        }
                        changed = true;
                    }
                }
                changed.then_some(updated)
            })
            .collect();
        for updated_view in views_to_remap {
            self.create_view(updated_view, true)?;
        }

        // Remap persisted SequenceDef.owned_by_id referencing any truncated (old_tid, old_cid)
        // to (new_tid, new_cid) (docs/internals/mvcc-and-transactions.md).
        let seqs_to_remap: Vec<rizzdb_core::SequenceDef> = self
            .live_sequences()
            .into_iter()
            .filter_map(|seq| {
                if let Some((old_tid, old_cid)) = seq.owned_by_id
                    && let Some((new_tid, smap, _)) = remap_lookup.get(&old_tid)
                {
                    let mut updated = (*seq).clone();
                    updated.owned_by_id = smap.get(&old_cid).map(|&new_cid| (*new_tid, new_cid));
                    return Some(updated);
                }
                None
            })
            .collect();
        for updated_seq in seqs_to_remap {
            self.alter_sequence(updated_seq)?;
        }
        for (old_tid, new_tid, slot_map, index_map) in comment_remaps {
            self.remap_comments_for_table(old_tid, new_tid, &slot_map, &index_map)?;
        }

        Ok(pairs)
    }
}
