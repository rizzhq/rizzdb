//! Transactional `ALTER TABLE` (`ADD`/`RENAME`/`DROP COLUMN`) DDL.

use super::*;

impl<'e> Txn<'e> {
    /// Stages `ALTER TABLE ... ADD COLUMN` inside this transaction (`ADR-0060`), conforming any
    /// buffered uncommitted writes on `table` to the new column list (with undo entries for
    /// savepoint rollback).
    pub fn add_column(
        &mut self,
        table: TableId,
        column: ColumnDef,
        default: Value,
    ) -> Result<ColumnId> {
        self.add_column_with_bound(table, column, default, None)
    }

    /// Stages `ALTER TABLE ADD COLUMN` with an optional persisted [`rizzdb_core::ColumnTypeBound`]
    /// inside this transaction (`ADR-0056` amendment, `ADR-0060`).
    pub fn add_column_with_bound(
        &mut self,
        table: TableId,
        column: ColumnDef,
        default: Value,
        type_bound: Option<rizzdb_core::ColumnTypeBound>,
    ) -> Result<ColumnId> {
        self.writable()?;
        self.enter()?;
        self.prepare_for_staged_ddl()?;
        let sp = self.savepoint();
        match self.add_column_inner(table, column, default, type_bound) {
            Ok(cid) => {
                self.release_savepoint(sp);
                Ok(cid)
            }
            Err(e) => {
                self.rollback_to(sp);
                Err(e)
            }
        }
    }

    pub(super) fn add_column_inner(
        &mut self,
        table: TableId,
        column: ColumnDef,
        default: Value,
        type_bound: Option<rizzdb_core::ColumnTypeBound>,
    ) -> Result<ColumnId> {
        crate::blobs::check_value_size(&default)?;
        if !column.nullable && default == Value::Null {
            let mut has_rows = false;
            self.scan_chunks(table, |rows| {
                if !rows.is_empty() {
                    has_rows = true;
                    return Ok(false);
                }
                Ok(true)
            })?;
            if has_rows {
                let col_idx = self
                    .catalog_view()
                    .catalog
                    .table_def(self.effective_catalog_version(), table)?
                    .columns
                    .len();
                return Err(Error::NullViolation {
                    column: ColumnId::new(u16::try_from(col_idx).unwrap_or(u16::MAX)),
                });
            }
        }
        let change = match type_bound {
            Some(type_bound) => SchemaChange::AddColumnBounded {
                column,
                default,
                type_bound,
            },
            None => SchemaChange::AddColumn { column, default },
        };
        let def = self.stage_alter_table(table, change)?;
        let new_cid = ColumnId::new(u16::try_from(def.columns.len() - 1).expect("col fits u16"));
        let normalized_default = def.default_of(new_cid).clone();
        let default_is_blob = crate::blobs::blob_payload(
            &normalized_default,
            self.engine.config.inline_value_threshold,
        )
        .is_some();
        let ordered_ixs = if default_is_blob {
            self.ordered_of(table)?
        } else {
            Vec::new()
        };
        let raw_rows: Vec<(RowId, WriteOp)> = self
            .state
            .overlay
            .unspilled_writes()
            .range((table, RowId::new(0))..)
            .take_while(|((wt, _), _)| *wt == table)
            .filter_map(|((_, rid), op)| match op {
                WriteOp::Insert(_) | WriteOp::Update(..) | WriteOp::Patch(..) => {
                    Some((*rid, op.clone()))
                }
                WriteOp::Delete(..) | WriteOp::Cancelled => None,
            })
            .collect();
        let mut patch_to_update: Vec<(RowId, Vec<IndexId>, rizzdb_index::ordered::IndexWrite)> =
            Vec::new();
        let mut rows: Vec<(RowId, WriteOp)> = Vec::with_capacity(raw_rows.len());
        for (rid, op) in raw_rows {
            let next_op = match op {
                WriteOp::Insert(row) => {
                    let mut vals = row.values().to_vec();
                    vals.push(normalized_default.clone());
                    let next_row = Row::with_blobs(vals, row.blobs().to_vec());
                    let (next_row, _) = self.externalize_row(&def, next_row)?;
                    WriteOp::Insert(next_row)
                }
                WriteOp::Update(row, prev_len) => {
                    let mut vals = row.values().to_vec();
                    vals.push(normalized_default.clone());
                    let next_row = Row::with_blobs(vals, row.blobs().to_vec());
                    let (next_row, _) = self.externalize_row(&def, next_row)?;
                    WriteOp::Update(next_row, prev_len)
                }
                WriteOp::Patch(row, changed, prev_len, base_ts) => {
                    let mut vals = row.values().to_vec();
                    vals.push(normalized_default.clone());
                    let next_row = Row::with_blobs(vals, row.blobs().to_vec());
                    let (next_row, ext_slots) = self.externalize_row(&def, next_row)?;
                    if !ext_slots.is_empty() {
                        let missing_old_ixs: Vec<OrderedIx> = ordered_ixs
                            .iter()
                            .filter(|ix| !self.state.indexes.has_old_for(table, rid, ix.id))
                            .cloned()
                            .collect();
                        let missing_unique_ixs: Vec<OrderedIx> = ordered_ixs
                            .iter()
                            .filter(|ix| {
                                ix.unique && !self.state.indexes.has_tuple_for(table, rid, ix.id)
                            })
                            .cloned()
                            .collect();
                        if !missing_old_ixs.is_empty() || !missing_unique_ixs.is_empty() {
                            let ix_cols: Vec<ColumnId> = missing_old_ixs
                                .iter()
                                .chain(&missing_unique_ixs)
                                .flat_map(|ix| ix.columns().iter().copied())
                                .collect();
                            // blob-budget: DDL index rebuild runs outside query ReadBudget
                            let resolved = crate::blobs::resolve_row_slots(
                                &next_row,
                                &ix_cols,
                                self.engine.blob_reader.as_ref(),
                            )?;
                            let old = if missing_old_ixs.is_empty() {
                                None
                            } else {
                                Some(rizzdb_index::ordered::old_entries(
                                    &missing_old_ixs,
                                    &def,
                                    &resolved,
                                    rid,
                                ))
                            };
                            let mut tuples = Vec::new();
                            for ix in &missing_unique_ixs {
                                let (prefix, null) = ix.prefix(&def, &resolved);
                                if !null {
                                    tuples.push((ix.id, prefix));
                                }
                            }
                            let touched_ids: Vec<IndexId> =
                                missing_unique_ixs.iter().map(|ix| ix.id).collect();
                            patch_to_update.push((
                                rid,
                                touched_ids,
                                rizzdb_index::ordered::IndexWrite {
                                    old,
                                    tuples,
                                    probes: Vec::new(),
                                },
                            ));
                        }
                        WriteOp::Update(next_row, prev_len)
                    } else {
                        WriteOp::Patch(next_row, changed, prev_len, base_ts)
                    }
                }
                WriteOp::Delete(..) | WriteOp::Cancelled => continue,
            };
            rows.push((rid, next_op));
        }
        let record_undo = !self.state.savepoints.is_empty();
        for (rid, missing_ids, w) in patch_to_update {
            self.state
                .indexes
                .record_subset_with_undo(table, rid, &missing_ids, w, record_undo);
        }
        for (rid, next_op) in rows {
            self.insert_write(table, rid, next_op)?;
        }
        Ok(new_cid)
    }

    /// Stages `ALTER TABLE ... RENAME COLUMN` inside this transaction (`ADR-0060`, `ADR-0099`).
    ///
    /// Rejects renaming a column referenced by a persisted view (`2BP01`) and updates any sequence
    /// owned by `(table, column)` so display ownership (`owned_by`) stays synchronized while
    /// preserving `owned_by_id`.
    pub fn rename_column(&mut self, table: TableId, column: ColumnId, name: &str) -> Result<()> {
        self.writable()?;
        self.enter()?;
        let (table_name, old_col_name) = {
            let def = self.table_def_unguarded(table)?;
            let col_name = def
                .columns
                .get(column.index())
                .map(|c| c.name.clone())
                .unwrap_or_default();
            (def.name.clone(), col_name)
        };
        let dep_views = self.dependent_views_for_table(table, Some(column));
        if let Some(vname) = dep_views.first() {
            return Err(Error::DependentObjectsStillExist {
                message: format!(
                    "cannot rename column \"{old_col_name}\" of table \"{table_name}\" because view \"{vname}\" depends on it"
                ),
            });
        }
        let owned_seqs: Vec<rizzdb_core::SequenceDef> = self
            .live_sequences()
            .into_iter()
            .filter(|seq| seq.is_owned_by(table, column, &table_name, &old_col_name))
            .map(|seq| {
                let mut updated = (*seq).clone();
                updated.owned_by = Some((table_name.clone(), name.to_owned()));
                updated.owned_by_id = Some((table, column));
                updated
            })
            .collect();
        let sp = self.savepoint();
        let res = (|| -> Result<()> {
            let change = SchemaChange::RenameColumn {
                column,
                name: name.to_owned(),
            };
            let _ = self.stage_alter_table(table, change)?;
            for seq in owned_seqs {
                self.alter_sequence(seq)?;
            }
            Ok(())
        })();
        match res {
            Ok(()) => {
                self.release_savepoint(sp);
                Ok(())
            }
            Err(e) => {
                self.rollback_to(sp);
                Err(e)
            }
        }
    }

    /// Stages `ALTER TABLE ... DROP COLUMN` (`RESTRICT`) inside this transaction (`ADR-0060`).
    pub fn drop_column(&mut self, table: TableId, column: ColumnId) -> Result<()> {
        self.drop_column_with_options(table, column, false)
    }

    /// Stages `ALTER TABLE ... DROP COLUMN ... [CASCADE | RESTRICT]` inside this transaction
    /// (`ADR-0060`, `ADR-0099`), conforming any buffered uncommitted writes on `table` so dropped
    /// slots hold `Value::Null` and are removed from `Patch` slot lists (with undo entries for
    /// savepoint rollback).
    ///
    /// With `cascade == false`, refuses with `2BP01` if any live view references `(table, column)`.
    /// With `cascade == true`, drops all transitive dependent views atomically. Sequences owned by
    /// the dropped column (`SERIAL` or `IDENTITY`) are always cascade-dropped with the column.
    pub fn drop_column_with_options(
        &mut self,
        table: TableId,
        column: ColumnId,
        cascade: bool,
    ) -> Result<()> {
        self.writable()?;
        self.enter()?;
        self.prepare_for_staged_ddl()?;
        let sp = self.savepoint();
        match self.drop_column_inner(table, column, cascade) {
            Ok(()) => {
                self.release_savepoint(sp);
                Ok(())
            }
            Err(e) => {
                self.rollback_to(sp);
                Err(e)
            }
        }
    }

    pub(super) fn drop_column_inner(
        &mut self,
        table: TableId,
        column: ColumnId,
        cascade: bool,
    ) -> Result<()> {
        let (table_name, col_name) = {
            let def = self.table_def_unguarded(table)?;
            let cname = def
                .columns
                .get(column.index())
                .map(|c| c.name.clone())
                .unwrap_or_default();
            (def.name.clone(), cname)
        };
        let owned_seqs: Vec<String> = self
            .live_sequences()
            .into_iter()
            .filter(|seq| seq.is_owned_by(table, column, &table_name, &col_name))
            .map(|seq| seq.name.clone())
            .collect();
        let mut seed_views = self.dependent_views_for_table(table, Some(column));
        for sq in &owned_seqs {
            seed_views.extend(self.dependent_views_for_sequence(sq));
        }
        let dep_views = self.transitive_dependent_views(seed_views);
        let mut seq_default_refs: Vec<(TableId, ColumnId, String, String)> = Vec::new();
        if !owned_seqs.is_empty() {
            for t in self.live_tables() {
                for (cid, col) in t.live_columns() {
                    if t.id == table && cid == column {
                        continue;
                    }
                    if let Some(expr) = t.constraints.default_exprs.get(&cid)
                        && owned_seqs
                            .iter()
                            .any(|sq| default_expr_references_sequence(expr, sq))
                    {
                        seq_default_refs.push((t.id, cid, t.name.clone(), col.name.clone()));
                    }
                }
            }
        }
        if !cascade {
            if let Some(vname) = dep_views.first() {
                return Err(Error::DependentObjectsStillExist {
                    message: format!(
                        "cannot drop column \"{col_name}\" of table \"{table_name}\" because view \"{vname}\" depends on it; use ALTER TABLE ... DROP COLUMN ... CASCADE"
                    ),
                });
            }
            if let Some((_, _, other_tbl, other_col)) = seq_default_refs.first() {
                return Err(Error::DependentObjectsStillExist {
                    message: format!(
                        "cannot drop column \"{col_name}\" of table \"{table_name}\" because default value for column \"{other_col}\" of table \"{other_tbl}\" depends on its owned sequence; use ALTER TABLE ... DROP COLUMN ... CASCADE"
                    ),
                });
            }
        }
        let _ = self.stage_alter_table(table, SchemaChange::DropColumn { column })?;
        if cascade {
            for vname in dep_views.into_iter().rev() {
                let _ = self.drop_view(&vname, true)?;
            }
            for (other_tid, other_cid, _, _) in seq_default_refs {
                let _ = self.stage_alter_table(
                    other_tid,
                    SchemaChange::DropColumnDefault { column: other_cid },
                )?;
            }
        }
        // Drop sequences owned by the dropped column (PostgreSQL always drops owned sequences
        // when their owning column is dropped).
        for sq in owned_seqs {
            self.drop_sequence_raw(&sq)?;
        }
        let table_def = self.table_def_unguarded(table)?;
        let ordered_ixs = self.ordered_of(table)?;
        let mut patch_to_update: Vec<(RowId, Vec<IndexId>, rizzdb_index::ordered::IndexWrite)> =
            Vec::new();
        let drop_slot = u16::try_from(column.index()).expect("column fits u16");
        let strip_dropped = |row: &Row, vals: Vec<Value>| -> Row {
            if !row.has_blobs() {
                return Row::new(vals);
            }
            let kept: Vec<_> = row
                .blobs()
                .iter()
                .copied()
                .filter(|(slot, _, _)| *slot != drop_slot)
                .collect();
            Row::with_blobs(vals, kept)
        };
        let mut rows: Vec<(RowId, WriteOp)> = Vec::new();
        for ((_, rid), op) in self
            .state
            .overlay
            .unspilled_writes()
            .range((table, RowId::new(0))..)
            .take_while(|((wt, _), _)| *wt == table)
        {
            let next_op = match op {
                WriteOp::Insert(row) => {
                    let mut vals = row.values().to_vec();
                    if let Some(slot) = vals.get_mut(column.index()) {
                        *slot = Value::Null;
                    }
                    WriteOp::Insert(strip_dropped(row, vals))
                }
                WriteOp::Update(row, prev_len) => {
                    let mut vals = row.values().to_vec();
                    if let Some(slot) = vals.get_mut(column.index()) {
                        *slot = Value::Null;
                    }
                    WriteOp::Update(strip_dropped(row, vals), *prev_len)
                }
                WriteOp::Patch(row, changed, prev_len, base_ts) => {
                    let mut vals = row.values().to_vec();
                    if let Some(slot) = vals.get_mut(column.index()) {
                        *slot = Value::Null;
                    }
                    let next_row = strip_dropped(row, vals);
                    let next_changed: Vec<ColumnId> =
                        changed.iter().copied().filter(|c| *c != column).collect();
                    if next_changed.is_empty() {
                        let missing_old_ixs: Vec<OrderedIx> = ordered_ixs
                            .iter()
                            .filter(|ix| !self.state.indexes.has_old_for(table, *rid, ix.id))
                            .cloned()
                            .collect();
                        let missing_unique_ixs: Vec<OrderedIx> = ordered_ixs
                            .iter()
                            .filter(|ix| {
                                ix.unique && !self.state.indexes.has_tuple_for(table, *rid, ix.id)
                            })
                            .cloned()
                            .collect();
                        if !missing_old_ixs.is_empty() || !missing_unique_ixs.is_empty() {
                            // None of `missing_old_ixs`'s columns were modified by the `Patch`, so
                            // `next_row` holds their exact committed values.
                            let ix_cols: Vec<ColumnId> = missing_old_ixs
                                .iter()
                                .chain(&missing_unique_ixs)
                                .flat_map(|ix| ix.columns().iter().copied())
                                .collect();
                            // blob-budget: DDL index rebuild runs outside query ReadBudget
                            let resolved = crate::blobs::resolve_row_slots(
                                &next_row,
                                &ix_cols,
                                self.engine.blob_reader.as_ref(),
                            )?;
                            let old = if missing_old_ixs.is_empty() {
                                None
                            } else {
                                Some(rizzdb_index::ordered::old_entries(
                                    &missing_old_ixs,
                                    &table_def,
                                    &resolved,
                                    *rid,
                                ))
                            };
                            let mut tuples = Vec::new();
                            for ix in &missing_unique_ixs {
                                let (prefix, null) = ix.prefix(&table_def, &resolved);
                                if !null {
                                    tuples.push((ix.id, prefix));
                                }
                            }
                            let touched_ids: Vec<IndexId> =
                                missing_unique_ixs.iter().map(|ix| ix.id).collect();
                            patch_to_update.push((
                                *rid,
                                touched_ids,
                                rizzdb_index::ordered::IndexWrite {
                                    old,
                                    tuples,
                                    probes: Vec::new(),
                                },
                            ));
                        }
                        WriteOp::Update(next_row, *prev_len)
                    } else {
                        WriteOp::Patch(next_row, next_changed, *prev_len, *base_ts)
                    }
                }
                WriteOp::Delete(..) | WriteOp::Cancelled => continue,
            };
            rows.push((*rid, next_op));
        }
        let record_undo = !self.state.savepoints.is_empty();
        for (rid, missing_ids, w) in patch_to_update {
            self.state
                .indexes
                .record_subset_with_undo(table, rid, &missing_ids, w, record_undo);
        }
        for (rid, next_op) in rows {
            self.insert_write(table, rid, next_op)?;
        }
        Ok(())
    }

    pub(super) fn stage_alter_table(
        &mut self,
        table: TableId,
        change: SchemaChange,
    ) -> Result<TableDef> {
        self.writable()?;
        self.enter()?;
        let next_def =
            {
                let store = self.catalog_view();
                let ver = self.effective_catalog_version();
                let current = store.catalog.table_def(ver, table)?;
                if let SchemaChange::DropColumn { column } = &change {
                    if current.is_key_column(*column) {
                        return Err(Error::InvalidSchema {
                            kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                            message: format!(
                                "cannot drop primary-key column {} of table {:?}",
                                column.index(),
                                current.name
                            ),
                        });
                    }
                    let indexed = store.catalog.indexes.iter().any(|e| {
                        e.version <= ver
                            && e.def.table == table
                            && e.def.columns().contains(column)
                            && !store.catalog.index_dropped(ver, e.def.id)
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
                    for other in store.catalog.live_tables(ver) {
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
                let next_ver = ver.next();
                current.evolve(&change, self.snapshot.read_ts, next_ver.get())?
            };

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
        s.overlay.catalog.add_table(CatalogEntry {
            commit_ts: read_ts,
            version: next_ver,
            def: std::sync::Arc::new(next_def.clone()),
        });
        s.ops.push(CatalogChange::AlterTable { table, change });
        if let Some(m) = mark {
            self.state.undo.push(UndoEntry::Ddl(m));
        }
        Ok(next_def)
    }
}
