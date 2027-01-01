//! Transactional `COMMENT ON` staging, lookup, cleanup, and table-rewrite remapping (`docs/internals/mvcc-and-transactions.md`).

use rizzdb_core::CommentTarget;

use super::*;

impl<'e> Txn<'e> {
    /// Returns all live object comments visible at this transaction's effective catalog version.
    pub fn live_comments(&self) -> BTreeMap<CommentTarget, String> {
        let ver = self.effective_catalog_version();
        let mut live: BTreeMap<CommentTarget, String> = BTreeMap::new();
        for entry in self
            .catalog_view()
            .catalog
            .comments
            .iter()
            .take_while(|e| e.version <= ver)
        {
            match &entry.comment {
                Some(text) => {
                    live.insert(entry.target.clone(), text.to_string());
                }
                None => {
                    live.remove(&entry.target);
                }
            }
        }
        live
    }

    /// Stages a `COMMENT ON` update or deletion (`Some("")` is normalized to `None`, matching
    /// PostgreSQL `CreateComments`; `docs/internals/mvcc-and-transactions.md`).
    pub fn set_comment(&mut self, target: CommentTarget, comment: Option<String>) -> Result<()> {
        self.writable()?;
        self.enter()?;
        target.validate()?;
        let normalized = comment.filter(|s| !s.is_empty());
        rizzdb_core::validate_comment_text(normalized.as_deref())?;
        self.stage_comment(target, normalized)
    }

    pub(super) fn stage_comment(
        &mut self,
        target: CommentTarget,
        comment: Option<String>,
    ) -> Result<()> {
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
        s.overlay
            .catalog
            .comments
            .push(crate::catalog::CommentEntry {
                commit_ts: read_ts,
                version: next_ver,
                target: target.clone(),
                comment: comment.as_deref().map(Arc::from),
            });
        s.ops.push(CatalogChange::SetComment { target, comment });
        if let Some(m) = mark {
            self.state.undo.push(UndoEntry::Ddl(m));
        }
        Ok(())
    }

    /// Clears comments for a dropped view and all of its columns (emitting tombstones only when
    /// comments currently exist).
    pub(super) fn clear_view_comments(&mut self, view_key: &rizzdb_core::ObjectName) -> Result<()> {
        let to_clear: Vec<CommentTarget> = self
            .live_comments()
            .into_keys()
            .filter(|t| match t {
                CommentTarget::View(v) => v == view_key,
                CommentTarget::ViewColumn { view, .. } => view == view_key,
                _ => false,
            })
            .collect();
        for target in to_clear {
            self.stage_comment(target, None)?;
        }
        Ok(())
    }

    /// Clears stale `ViewColumn` comments whose columns no longer exist after `CREATE OR REPLACE VIEW`.
    pub(super) fn prune_replaced_view_column_comments(
        &mut self,
        view_key: &rizzdb_core::ObjectName,
        columns: &[(String, rizzdb_core::DataType)],
    ) -> Result<()> {
        let live_cols: BTreeSet<&str> = columns.iter().map(|(name, _)| name.as_str()).collect();
        let stale: Vec<CommentTarget> = self
            .live_comments()
            .into_keys()
            .filter(|t| match t {
                CommentTarget::ViewColumn { view, column } => {
                    view == view_key && !live_cols.contains(column.as_str())
                }
                _ => false,
            })
            .collect();
        for target in stale {
            self.stage_comment(target, None)?;
        }
        Ok(())
    }

    /// Clears a schema comment on `DROP SCHEMA` if one exists.
    pub(super) fn clear_schema_comment(&mut self, schema: &str) -> Result<()> {
        let target = CommentTarget::Schema(schema.to_owned());
        if self.live_comments().contains_key(&target) {
            self.stage_comment(target, None)?;
        }
        Ok(())
    }

    /// Clears an index comment on `DROP INDEX` if one exists.
    pub(super) fn clear_index_comment(&mut self, index: IndexId) -> Result<()> {
        let target = CommentTarget::Index(index);
        if self.live_comments().contains_key(&target) {
            self.stage_comment(target, None)?;
        }
        Ok(())
    }

    /// Clears a constraint comment on `DROP CONSTRAINT` if one exists.
    pub(super) fn clear_constraint_comment(&mut self, table: TableId, name: &str) -> Result<()> {
        let target = CommentTarget::Constraint {
            table,
            name: name.to_owned(),
        };
        if self.live_comments().contains_key(&target) {
            self.stage_comment(target, None)?;
        }
        Ok(())
    }

    /// Clears a column comment on `DROP COLUMN` if one exists.
    pub(super) fn clear_column_comment(&mut self, table: TableId, column: ColumnId) -> Result<()> {
        let target = CommentTarget::Column { table, column };
        if self.live_comments().contains_key(&target) {
            self.stage_comment(target, None)?;
        }
        Ok(())
    }

    /// Clears a user-defined enum type comment on `DROP TYPE` if one exists.
    pub(super) fn clear_enum_comment(&mut self, enum_id: rizzdb_core::EnumTypeId) -> Result<()> {
        let target = CommentTarget::Enum(enum_id);
        if self.live_comments().contains_key(&target) {
            self.stage_comment(target, None)?;
        }
        Ok(())
    }

    /// Clears all live comments owned by `table` (table, columns, constraints, and owned indexes)
    /// on `DROP TABLE` in a single pass.
    pub(super) fn clear_table_comments(
        &mut self,
        table: TableId,
        table_indexes: &[IndexId],
    ) -> Result<()> {
        let index_set: BTreeSet<IndexId> = table_indexes.iter().copied().collect();
        let to_clear: Vec<CommentTarget> = self
            .live_comments()
            .into_keys()
            .filter(|t| match t {
                CommentTarget::Table(tid)
                | CommentTarget::Column { table: tid, .. }
                | CommentTarget::Constraint { table: tid, .. } => *tid == table,
                CommentTarget::Index(idx) => index_set.contains(idx),
                CommentTarget::View(_)
                | CommentTarget::ViewColumn { .. }
                | CommentTarget::Schema(_)
                | CommentTarget::Enum(_) => false,
            })
            .collect();
        for target in to_clear {
            self.stage_comment(target, None)?;
        }
        Ok(())
    }

    /// Moves a constraint comment on `RENAME CONSTRAINT` if one exists.
    pub(super) fn rename_constraint_comment(
        &mut self,
        table: TableId,
        old_name: &str,
        new_name: &str,
    ) -> Result<()> {
        if old_name == new_name {
            return Ok(());
        }
        let old_target = CommentTarget::Constraint {
            table,
            name: old_name.to_owned(),
        };
        let Some(text) = self.live_comments().remove(&old_target) else {
            return Ok(());
        };
        self.stage_comment(old_target, None)?;
        self.stage_comment(
            CommentTarget::Constraint {
                table,
                name: new_name.to_owned(),
            },
            Some(text),
        )
    }

    /// Clears a dropped `CHECK` constraint's comment and remaps comments of subsequent unnamed
    /// `CHECK` constraints (`old_k > dropped_pos`) whose positional `effective_check_name` shifted
    /// down by 1. No-op (zero WAL ops) when no affected check has a live comment.
    pub(super) fn remap_check_comments_after_drop(
        &mut self,
        table: TableId,
        old_def: &TableDef,
        new_def: &TableDef,
        dropped_pos: usize,
    ) -> Result<()> {
        let live = self.live_comments();
        if live.is_empty() {
            return Ok(());
        }
        let mut to_clear: BTreeSet<String> = BTreeSet::new();
        let mut to_write: BTreeMap<String, String> = BTreeMap::new();

        let dropped_key = old_def.effective_check_name(dropped_pos);
        if live.contains_key(&CommentTarget::Constraint {
            table,
            name: dropped_key.clone(),
        }) {
            to_clear.insert(dropped_key);
        }
        for old_k in (dropped_pos + 1)..old_def.constraints.checks.len() {
            if old_def.constraints.checks[old_k].name.is_some() {
                continue;
            }
            let old_key = old_def.effective_check_name(old_k);
            if let Some(text) = live.get(&CommentTarget::Constraint {
                table,
                name: old_key.clone(),
            }) {
                let new_key = new_def.effective_check_name(old_k - 1);
                to_clear.insert(old_key);
                to_write.insert(new_key, text.clone());
            }
        }
        for old_key in to_clear {
            if !to_write.contains_key(&old_key) {
                self.stage_comment(
                    CommentTarget::Constraint {
                        table,
                        name: old_key,
                    },
                    None,
                )?;
            }
        }
        for (new_key, text) in to_write {
            self.stage_comment(
                CommentTarget::Constraint {
                    table,
                    name: new_key,
                },
                Some(text),
            )?;
        }
        Ok(())
    }

    /// Builds an `old_index_id -> new_index_id` map pairing old and rebuilt indexes by name.
    pub(super) fn build_index_id_remap(
        old_indexes: &[IndexDef],
        new_indexes: &[IndexDef],
    ) -> FxMap<IndexId, IndexId> {
        let mut map = FxMap::default();
        for old_idx in old_indexes {
            if let Some(new_idx) = new_indexes.iter().find(|ni| ni.name == old_idx.name) {
                map.insert(old_idx.id, new_idx.id);
            }
        }
        map
    }

    /// Remaps live table, column, index, and surviving constraint comments from `old_tid` to
    /// `new_tid` after `TRUNCATE` or table-rewriting `ALTER TABLE`, tombstoning the replaced old
    /// targets so dead entries never accumulate. No-op if `old_tid` has no live comments.
    pub(super) fn remap_comments_for_table(
        &mut self,
        old_tid: TableId,
        new_tid: TableId,
        slot_map: &FxMap<ColumnId, ColumnId>,
        index_map: &FxMap<IndexId, IndexId>,
    ) -> Result<()> {
        let comments = self.live_comments();
        if comments.is_empty() {
            return Ok(());
        }
        let new_def = self.table_def_unguarded(new_tid)?;
        let new_indexes = self.indexes_of(new_tid);
        let old_index_ids: BTreeSet<IndexId> = {
            let store = self.catalog_view();
            let ver = self.effective_catalog_version();
            store
                .catalog
                .indexes
                .iter()
                .filter(|e| e.version <= ver && e.def.table == old_tid)
                .map(|e| e.def.id)
                .collect()
        };
        let mut to_clear: Vec<CommentTarget> = Vec::new();
        let mut remapped: Vec<(CommentTarget, String)> = Vec::new();
        for (target, text) in comments {
            match target {
                CommentTarget::Table(t) if t == old_tid => {
                    to_clear.push(CommentTarget::Table(old_tid));
                    remapped.push((CommentTarget::Table(new_tid), text));
                }
                CommentTarget::Column { table, column } if table == old_tid => {
                    to_clear.push(CommentTarget::Column {
                        table: old_tid,
                        column,
                    });
                    if let Some(&new_col) = slot_map.get(&column) {
                        remapped.push((
                            CommentTarget::Column {
                                table: new_tid,
                                column: new_col,
                            },
                            text,
                        ));
                    }
                }
                CommentTarget::Index(old_idx) if old_index_ids.contains(&old_idx) => {
                    to_clear.push(CommentTarget::Index(old_idx));
                    if let Some(&new_idx) = index_map.get(&old_idx) {
                        remapped.push((CommentTarget::Index(new_idx), text));
                    }
                }
                CommentTarget::Constraint { table, name } if table == old_tid => {
                    to_clear.push(CommentTarget::Constraint {
                        table: old_tid,
                        name: name.clone(),
                    });
                    if table_has_constraint_txn(&new_def, &new_indexes, &name) {
                        remapped.push((
                            CommentTarget::Constraint {
                                table: new_tid,
                                name,
                            },
                            text,
                        ));
                    }
                }
                _ => {}
            }
        }
        for old_target in to_clear {
            self.stage_comment(old_target, None)?;
        }
        for (new_target, text) in remapped {
            self.stage_comment(new_target, Some(text))?;
        }
        Ok(())
    }
}

fn table_has_constraint_txn(def: &TableDef, indexes: &[IndexDef], name: &str) -> bool {
    if def.has_primary_key() {
        let pk_name = def
            .primary_key_index
            .and_then(|pk_id| indexes.iter().find(|ix| ix.id == pk_id))
            .map(|ix| ix.name.clone())
            .unwrap_or_else(|| format!("{}_pkey", def.name.name()));
        if pk_name == name {
            return true;
        }
    }
    if indexes.iter().any(|ix| {
        ix.is_constraint_eligible_unique() && !ix.is_primary_key_of(def) && ix.name == name
    }) {
        return true;
    }
    if (0..def.constraints.checks.len()).any(|k| def.effective_check_name(k) == name) {
        return true;
    }
    def.constraints
        .foreign_keys
        .iter()
        .any(|fk| def.effective_fk_name(fk) == name)
}
