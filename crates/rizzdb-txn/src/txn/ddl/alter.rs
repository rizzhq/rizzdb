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
    /// inside this transaction (`docs/internals/mvcc-and-transactions.md` amendment, `ADR-0060`).
    pub fn add_column_with_bound(
        &mut self,
        table: TableId,
        column: ColumnDef,
        default: Value,
        type_bound: Option<rizzdb_core::ColumnTypeBound>,
    ) -> Result<ColumnId> {
        self.writable()?;
        self.enter()?;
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
        if let Some(eid) = column.data_type.enum_type_id()
            && self.enum_def(eid).is_none()
        {
            return Err(Error::InvalidSchema {
                kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                message: format!(
                    "column '{}' references unknown or dropped enum type {eid}",
                    column.name
                ),
            });
        }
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
        if !self.state.overlay.has_table(table) {
            return Ok(new_cid);
        }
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
        const BATCH: usize = 1024;
        let record_undo = !self.state.savepoints.is_empty();
        let mut cursor = RowId::new(0);
        loop {
            let mut raw_rows: Vec<(RowId, WriteOp)> = Vec::new();
            let mut last_rid: Option<RowId> = None;
            {
                let mut iter = self.state.overlay.table_iter_from(table, cursor)?;
                while raw_rows.len() < BATCH {
                    let Some((rid, op)) = iter.next_entry()? else {
                        break;
                    };
                    last_rid = Some(rid);
                    match op.as_ref() {
                        WriteOp::Insert(_) | WriteOp::Update(..) | WriteOp::Patch(..) => {
                            raw_rows.push((rid, op.into_owned()));
                        }
                        WriteOp::Delete(..) | WriteOp::Cancelled => {}
                    }
                }
            }
            let Some(last_rid) = last_rid else {
                break;
            };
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
                                    ix.unique
                                        && !self.state.indexes.has_tuple_for(table, rid, ix.id)
                                })
                                .cloned()
                                .collect();
                            if !missing_old_ixs.is_empty() || !missing_unique_ixs.is_empty() {
                                let ix_cols: Vec<ColumnId> = missing_old_ixs
                                    .iter()
                                    .chain(&missing_unique_ixs)
                                    .flat_map(|ix| ix.referenced_columns().iter().copied())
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
                                    )?)
                                };
                                let mut tuples = Vec::new();
                                for ix in &missing_unique_ixs {
                                    if let Some((prefix, null)) = ix.eval_prefix(&def, &resolved)?
                                        && !null
                                    {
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
            for (rid, missing_ids, w) in patch_to_update {
                self.state.indexes.record_subset_with_undo(
                    table,
                    rid,
                    &missing_ids,
                    w,
                    record_undo,
                );
            }
            for (rid, next_op) in rows {
                let est = super::super::write::estimate_write_op_bytes(&next_op);
                self.maybe_spill_before(est)?;
                self.insert_write(table, rid, next_op)?;
            }
            match last_rid.sequence.checked_add(1) {
                Some(next_seq) => cursor = RowId::new(next_seq),
                None => break,
            }
        }
        Ok(new_cid)
    }

    /// Stages `ALTER TABLE ... RENAME COLUMN` inside this transaction (`ADR-0060`, `docs/internals/mvcc-and-transactions.md`).
    ///
    /// Rejects renaming a column referenced by a persisted view (`2BP01`) and updates any sequence
    /// owned by `(table, column)` so display ownership (`owned_by`) stays synchronized while
    /// preserving `owned_by_id`.
    pub fn rename_column(&mut self, table: TableId, column: ColumnId, name: &str) -> Result<()> {
        self.writable()?;
        self.enter()?;
        let old_def = self.table_def_unguarded(table)?;
        let table_name = old_def.name.clone();
        let old_col_name = old_def
            .columns
            .get(column.index())
            .map(|c| c.name.clone())
            .unwrap_or_default();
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
            let new_def = self.stage_alter_table(table, change)?;
            for (old_fk, new_fk) in old_def
                .constraints
                .foreign_keys
                .iter()
                .zip(&new_def.constraints.foreign_keys)
            {
                if old_fk.name.is_none() {
                    let old_cname = old_def.effective_fk_name(old_fk);
                    let new_cname = new_def.effective_fk_name(new_fk);
                    if old_cname != new_cname {
                        self.rename_constraint_comment(table, &old_cname, &new_cname)?;
                    }
                }
            }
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
    /// (`ADR-0060`, `docs/internals/mvcc-and-transactions.md`), conforming any buffered uncommitted writes on `table` so dropped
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
        let owned_seqs: Vec<(rizzdb_core::SequenceId, rizzdb_core::ObjectName)> = self
            .live_sequences()
            .into_iter()
            .filter(|seq| seq.is_owned_by(table, column, &table_name, &col_name))
            .map(|seq| (seq.id, seq.name.clone()))
            .collect();
        let mut seed_views = self.dependent_views_for_table(table, Some(column));
        for &(sq_id, _) in &owned_seqs {
            seed_views.extend(self.dependent_views_for_sequence(sq_id));
        }
        let dep_views = self.transitive_dependent_views(seed_views);
        let mut seq_default_refs: Vec<(TableId, ColumnId, rizzdb_core::ObjectName, String)> =
            Vec::new();
        if !owned_seqs.is_empty() {
            for t in self.live_tables() {
                for (cid, col) in t.live_columns() {
                    if t.id == table && cid == column {
                        continue;
                    }
                    if let Some(expr) = t.constraints.default_exprs.get(&cid)
                        && owned_seqs
                            .iter()
                            .any(|&(sq_id, _)| expr.references_sequence(sq_id))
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
        for (sq_id, sq_name) in owned_seqs {
            self.drop_sequence_raw(sq_id, &sq_name)?;
        }
        self.clear_column_comment(table, column)?;
        let table_def = self.table_def_unguarded(table)?;
        let ordered_ixs = self.ordered_of(table)?;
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
        if !self.state.overlay.has_table(table) {
            return Ok(());
        }
        const BATCH: usize = 1024;
        let record_undo = !self.state.savepoints.is_empty();
        let mut cursor = RowId::new(0);
        loop {
            let mut raw_rows: Vec<(RowId, WriteOp)> = Vec::new();
            let mut last_rid: Option<RowId> = None;
            {
                let mut iter = self.state.overlay.table_iter_from(table, cursor)?;
                while raw_rows.len() < BATCH {
                    let Some((rid, op)) = iter.next_entry()? else {
                        break;
                    };
                    last_rid = Some(rid);
                    match op.as_ref() {
                        WriteOp::Insert(_) | WriteOp::Update(..) | WriteOp::Patch(..) => {
                            raw_rows.push((rid, op.into_owned()));
                        }
                        WriteOp::Delete(..) | WriteOp::Cancelled => {}
                    }
                }
            }
            let Some(last_rid) = last_rid else {
                break;
            };
            let mut patch_to_update: Vec<(RowId, Vec<IndexId>, rizzdb_index::ordered::IndexWrite)> =
                Vec::new();
            let mut rows: Vec<(RowId, WriteOp)> = Vec::with_capacity(raw_rows.len());
            for (rid, op) in raw_rows {
                let next_op = match op {
                    WriteOp::Insert(row) => {
                        let mut vals = row.values().to_vec();
                        if let Some(slot) = vals.get_mut(column.index()) {
                            *slot = Value::Null;
                        }
                        WriteOp::Insert(strip_dropped(&row, vals))
                    }
                    WriteOp::Update(row, prev_len) => {
                        let mut vals = row.values().to_vec();
                        if let Some(slot) = vals.get_mut(column.index()) {
                            *slot = Value::Null;
                        }
                        WriteOp::Update(strip_dropped(&row, vals), prev_len)
                    }
                    WriteOp::Patch(row, changed, prev_len, base_ts) => {
                        let mut vals = row.values().to_vec();
                        if let Some(slot) = vals.get_mut(column.index()) {
                            *slot = Value::Null;
                        }
                        let next_row = strip_dropped(&row, vals);
                        let next_changed: Vec<ColumnId> =
                            changed.iter().copied().filter(|c| *c != column).collect();
                        if next_changed.is_empty() {
                            let missing_old_ixs: Vec<OrderedIx> = ordered_ixs
                                .iter()
                                .filter(|ix| !self.state.indexes.has_old_for(table, rid, ix.id))
                                .cloned()
                                .collect();
                            let missing_unique_ixs: Vec<OrderedIx> = ordered_ixs
                                .iter()
                                .filter(|ix| {
                                    ix.unique
                                        && !self.state.indexes.has_tuple_for(table, rid, ix.id)
                                })
                                .cloned()
                                .collect();
                            if !missing_old_ixs.is_empty() || !missing_unique_ixs.is_empty() {
                                // None of `missing_old_ixs`'s columns were modified by the `Patch`, so
                                // `next_row` holds their exact committed values.
                                let ix_cols: Vec<ColumnId> = missing_old_ixs
                                    .iter()
                                    .chain(&missing_unique_ixs)
                                    .flat_map(|ix| ix.referenced_columns().iter().copied())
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
                                        rid,
                                    )?)
                                };
                                let mut tuples = Vec::new();
                                for ix in &missing_unique_ixs {
                                    if let Some((prefix, null)) =
                                        ix.eval_prefix(&table_def, &resolved)?
                                        && !null
                                    {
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
                            WriteOp::Patch(next_row, next_changed, prev_len, base_ts)
                        }
                    }
                    WriteOp::Delete(..) | WriteOp::Cancelled => continue,
                };
                rows.push((rid, next_op));
            }
            for (rid, missing_ids, w) in patch_to_update {
                self.state.indexes.record_subset_with_undo(
                    table,
                    rid,
                    &missing_ids,
                    w,
                    record_undo,
                );
            }
            for (rid, next_op) in rows {
                let est = super::super::write::estimate_write_op_bytes(&next_op);
                self.maybe_spill_before(est)?;
                self.insert_write(table, rid, next_op)?;
            }
            match last_rid.sequence.checked_add(1) {
                Some(next_seq) => cursor = RowId::new(next_seq),
                None => break,
            }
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
        let (next_def, validated_fk_parents) =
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
                    let indexed = store
                        .catalog
                        .indexes_of(ver, table)
                        .iter()
                        .any(|d| d.referenced_columns().contains(column));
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
                        return Err(Error::foreign_key_violation(
                            current.name.display_sql(),
                            current.effective_fk_name(fk),
                        ));
                    }
                    for other in store.catalog.live_tables(ver) {
                        if other.id == table {
                            continue;
                        }
                        if let Some(fk) = other.constraints.foreign_keys.iter().find(|fk| {
                            fk.parent_table == table && fk.parent_columns.contains(column)
                        }) {
                            return Err(Error::foreign_key_violation(
                                other.name.display_sql(),
                                other.effective_fk_name(fk),
                            ));
                        }
                    }
                }
                let validated_fk_parents: Vec<TableId> =
                    if let SchemaChange::ValidateConstraint { name } = &change {
                        current
                            .constraints
                            .foreign_keys
                            .iter()
                            .filter(|fk| {
                                current.effective_fk_name(fk) == *name
                                    && fk.parent_table != table
                                    && fk.parent_table
                                        != rizzdb_core::ForeignKeyConstraint::SELF_TABLE_SENTINEL
                            })
                            .map(|fk| fk.parent_table)
                            .collect()
                    } else {
                        Vec::new()
                    };
                let next_ver = ver.next();
                let next_def = current.evolve(&change, self.snapshot.read_ts, next_ver.get())?;
                (next_def, validated_fk_parents)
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
        s.validated_fk_parents.extend(validated_fk_parents);
        s.ops.push(CatalogChange::AlterTable { table, change });
        if let Some(m) = mark {
            self.state.undo.push(UndoEntry::Ddl(m));
        }
        Ok(next_def)
    }

    /// Stages `ALTER TABLE ... RENAME TO new_name` inside this transaction (`docs/internals/mvcc-and-transactions.md`).
    ///
    /// `new_name` is the new local table name within the table's existing schema.
    pub fn rename_table(&mut self, table: TableId, new_name: &str) -> Result<()> {
        self.writable()?;
        self.enter()?;
        if new_name.is_empty() {
            return Err(Error::InvalidSchema {
                kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                message: "empty table name".to_owned(),
            });
        }
        let old_def = self.table_def_unguarded(table)?;
        let target_obj = rizzdb_core::ObjectName::new(old_def.name.schema(), new_name);
        if old_def.name == target_obj {
            return Ok(());
        }
        let old_name = old_def.name.clone();
        let dep_views = self.dependent_views_for_table(table, None);
        if let Some(vname) = dep_views.first() {
            return Err(Error::DependentObjectsStillExist {
                message: format!(
                    "cannot rename table \"{old_name}\" because view \"{vname}\" depends on it"
                ),
            });
        }
        let collision = {
            let store = self.catalog_view();
            let ver = self.effective_catalog_version();
            store.catalog.table_by_name(ver, &target_obj).is_ok()
                || store.catalog.view_by_name(ver, &target_obj).is_some()
                || store.catalog.sequence_by_name(ver, &target_obj).is_some()
        };
        if collision {
            return Err(Error::TableExists {
                name: target_obj.display_sql(),
            });
        }
        let owned_seqs: Vec<rizzdb_core::SequenceDef> = self
            .live_sequences()
            .into_iter()
            .filter(|seq| seq.is_owned_by_table(table, &old_name))
            .map(|seq| {
                let mut updated = (*seq).clone();
                if let Some((_, col_name)) = updated.owned_by.take() {
                    updated.owned_by = Some((target_obj.clone(), col_name));
                }
                updated
            })
            .collect();
        let sp = self.savepoint();
        let res = (|| -> Result<()> {
            let new_def = self.stage_alter_table(
                table,
                SchemaChange::RenameTable {
                    name: new_name.to_owned(),
                },
            )?;
            for (old_fk, new_fk) in old_def
                .constraints
                .foreign_keys
                .iter()
                .zip(&new_def.constraints.foreign_keys)
            {
                if old_fk.name.is_none() {
                    let old_cname = old_def.effective_fk_name(old_fk);
                    let new_cname = new_def.effective_fk_name(new_fk);
                    if old_cname != new_cname {
                        self.rename_constraint_comment(table, &old_cname, &new_cname)?;
                    }
                }
            }
            for k in 0..old_def
                .constraints
                .checks
                .len()
                .min(new_def.constraints.checks.len())
            {
                if old_def.constraints.checks[k].name.is_none() {
                    let old_cname = old_def.effective_check_name(k);
                    let new_cname = new_def.effective_check_name(k);
                    if old_cname != new_cname {
                        self.rename_constraint_comment(table, &old_cname, &new_cname)?;
                    }
                }
            }
            if old_def.has_primary_key() && old_def.primary_key_index.is_none() {
                let old_pk = format!("{}_pkey", old_def.name.name());
                let new_pk = format!("{}_pkey", new_def.name.name());
                if old_pk != new_pk {
                    self.rename_constraint_comment(table, &old_pk, &new_pk)?;
                }
            }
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

    /// Stages `ALTER TABLE ... ALTER COLUMN col SET DEFAULT expr` (`docs/internals/mvcc-and-transactions.md`).
    pub fn set_column_default(
        &mut self,
        table: TableId,
        column: ColumnId,
        expr: rizzdb_core::CatalogExpr,
    ) -> Result<()> {
        let _ = self.stage_alter_table(table, SchemaChange::SetColumnDefault { column, expr })?;
        Ok(())
    }

    /// Stages `ALTER TABLE ... ALTER COLUMN col DROP DEFAULT` (`docs/internals/mvcc-and-transactions.md`).
    pub fn drop_column_default(&mut self, table: TableId, column: ColumnId) -> Result<()> {
        let _ = self.stage_alter_table(table, SchemaChange::DropColumnDefault { column })?;
        Ok(())
    }

    /// Stages `ALTER TABLE ... ADD [CONSTRAINT name] CHECK (...) [NOT VALID]` (`docs/internals/mvcc-and-transactions.md`).
    pub fn add_check_constraint(
        &mut self,
        table: TableId,
        check: rizzdb_core::CheckConstraint,
    ) -> Result<()> {
        let _ = self.stage_alter_table(table, SchemaChange::AddCheck { check })?;
        Ok(())
    }

    /// Stages `ALTER TABLE ... ADD [CONSTRAINT name] FOREIGN KEY (...) [NOT VALID]` (`docs/internals/mvcc-and-transactions.md`).
    pub fn add_foreign_key_constraint(
        &mut self,
        table: TableId,
        fk: rizzdb_core::ForeignKeyConstraint,
    ) -> Result<()> {
        let _ = self.stage_alter_table(table, SchemaChange::AddForeignKey { fk })?;
        Ok(())
    }

    /// Stages `ALTER TABLE ... DROP CONSTRAINT name` for a `CHECK` constraint (`docs/internals/mvcc-and-transactions.md`).
    pub fn drop_check_constraint(&mut self, table: TableId, name: &str) -> Result<()> {
        self.writable()?;
        self.enter()?;
        let old_def = self.table_def_unguarded(table)?;
        let dropped_pos = old_def
            .constraints
            .checks
            .iter()
            .enumerate()
            .position(|(i, _)| old_def.effective_check_name(i) == name);
        let sp = self.savepoint();
        let res = (|| -> Result<()> {
            let new_def = self.stage_alter_table(
                table,
                SchemaChange::DropCheck {
                    name: name.to_owned(),
                },
            )?;
            if let Some(pos) = dropped_pos {
                self.remap_check_comments_after_drop(table, &old_def, &new_def, pos)?;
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

    /// Stages `ALTER TABLE ... DROP CONSTRAINT name` for a `FOREIGN KEY` constraint (`docs/internals/mvcc-and-transactions.md`).
    pub fn drop_foreign_key_constraint(&mut self, table: TableId, name: &str) -> Result<()> {
        self.writable()?;
        self.enter()?;
        let sp = self.savepoint();
        let res = (|| -> Result<()> {
            let _ = self.stage_alter_table(
                table,
                SchemaChange::DropForeignKey {
                    name: name.to_owned(),
                },
            )?;
            self.clear_constraint_comment(table, name)?;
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

    /// Stages `ALTER TABLE ... RENAME CONSTRAINT old TO new` for `CHECK`/`FOREIGN KEY` (`docs/internals/mvcc-and-transactions.md`).
    pub fn rename_constraint(
        &mut self,
        table: TableId,
        old_name: &str,
        new_name: &str,
    ) -> Result<()> {
        self.writable()?;
        self.enter()?;
        let sp = self.savepoint();
        let res = (|| -> Result<()> {
            let _ = self.stage_alter_table(
                table,
                SchemaChange::RenameConstraint {
                    old_name: old_name.to_owned(),
                    new_name: new_name.to_owned(),
                },
            )?;
            self.rename_constraint_comment(table, old_name, new_name)?;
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

    /// Stages `ALTER TABLE ... VALIDATE CONSTRAINT name` (`docs/internals/mvcc-and-transactions.md`).
    pub fn validate_constraint(&mut self, table: TableId, name: &str) -> Result<()> {
        let _ = self.stage_alter_table(
            table,
            SchemaChange::ValidateConstraint {
                name: name.to_owned(),
            },
        )?;
        Ok(())
    }

    /// Stages `CatalogChange::RenameIndex` inside this transaction (`docs/internals/mvcc-and-transactions.md`).
    pub fn rename_index(&mut self, index: IndexId, new_name: &str) -> Result<()> {
        self.writable()?;
        self.enter()?;
        if new_name.is_empty() {
            return Err(Error::InvalidSchema {
                kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                message: "empty index name".to_owned(),
            });
        }
        let (old_table, old_name, updated_def) = {
            let store = self.catalog_view();
            let ver = self.effective_catalog_version();
            if store.catalog.index_dropped(ver, index) {
                return Err(Error::UnknownIndex { index });
            }
            let cur = store.catalog.index_def(ver, index)?;
            if cur.name == new_name {
                return Ok(());
            }
            let table_def = store.catalog.table_def(ver, cur.table)?;
            if store
                .catalog
                .index_by_name(ver, table_def.name.schema(), new_name)
                .is_some()
            {
                return Err(Error::schema_error(
                    rizzdb_core::SchemaErrorKind::DuplicateObject,
                    format!("index or constraint {new_name:?} already exists"),
                ));
            }
            let old_name = cur.name.clone();
            let old_table = cur.table;
            let mut next = cur.clone();
            next.name = new_name.to_owned();
            (old_table, old_name, next)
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
        s.overlay.catalog.add_index(IndexEntry {
            commit_ts: read_ts,
            version: next_ver,
            def: updated_def,
        });
        s.ops.push(CatalogChange::RenameIndex {
            index,
            name: new_name.to_owned(),
        });
        if let Some(m) = mark {
            self.state.undo.push(UndoEntry::Ddl(m));
        }
        self.rename_constraint_comment(old_table, &old_name, new_name)?;
        Ok(())
    }

    /// Atomically replaces `table` with a compacted schema (`new_columns`, `new_primary_key`,
    /// `new_constraints`) by streaming live rows through `transform_row` into a `MemoryGuard`-
    /// bounded [`crate::txn::spill::RowSpillBuffer`], swapping catalog state, and streaming rows
    /// back into the replacement table inside a savepoint (`docs/internals/mvcc-and-transactions.md`).
    ///
    /// Preserves the `columns_extend` (`ADR-0020`) and `Column` storage `G2` nullability
    /// invariants by dropping the old `TableId`, creating the replacement table with rebuilt
    /// primary and secondary indexes, re-inserting converted rows with per-row cooperative
    /// cancellation, and remapping incoming foreign keys, view dependencies, and owned sequences
    /// atomically inside a savepoint.
    #[allow(clippy::too_many_arguments)]
    pub fn rewrite_table_streaming(
        &mut self,
        table: TableId,
        new_columns: Vec<ColumnDef>,
        new_primary_key: Vec<ColumnId>,
        new_constraints: TableConstraints,
        slot_map: &rizzdb_core::FxMap<ColumnId, ColumnId>,
        pk_index_name: Option<String>,
        transform_row: impl FnMut(&Row) -> Result<Vec<Value>>,
    ) -> Result<TableId> {
        let empty = rizzdb_core::FxMap::new();
        self.rewrite_table_streaming_with_recompiled_indexes(
            table,
            new_columns,
            new_primary_key,
            new_constraints,
            slot_map,
            pk_index_name,
            &empty,
            transform_row,
        )
    }

    /// Rewrites `table` like [`Self::rewrite_table_streaming`], substituting any re-compiled
    /// `IndexKind`s in `recompiled_indexes` (used by `ALTER COLUMN TYPE` when an expression or
    /// partial index references the altered column; `docs/internals/indexes-and-segments.md`).
    #[allow(clippy::too_many_arguments)]
    pub fn rewrite_table_streaming_with_recompiled_indexes(
        &mut self,
        table: TableId,
        new_columns: Vec<ColumnDef>,
        new_primary_key: Vec<ColumnId>,
        new_constraints: TableConstraints,
        slot_map: &rizzdb_core::FxMap<ColumnId, ColumnId>,
        pk_index_name: Option<String>,
        recompiled_indexes: &rizzdb_core::FxMap<IndexId, IndexKind>,
        mut transform_row: impl FnMut(&Row) -> Result<Vec<Value>>,
    ) -> Result<TableId> {
        self.writable()?;
        self.enter()?;
        // Scan stage: stream live rows through `transform_row` into a `MemoryGuard`-metered
        // `RowSpillBuffer` before mutating catalog state so validation/cast/cancel errors fail
        // fast without DDL undo work and large tables spill cleanly to VFS instead of
        // materializing unbounded `Vec<Row>` copies in memory.
        let stmt = self.statement();
        let res = stmt.get();
        let mut staged = self.row_spill_buffer();
        self.scan_chunks(table, |chunk| {
            for (_, row) in chunk {
                res.check_cancel()?;
                let vals = transform_row(&row)?;
                staged.push(vals)?;
            }
            Ok(true)
        })?;

        let sp = self.savepoint();
        match self.rewrite_table_inner(
            table,
            new_columns,
            new_primary_key,
            new_constraints,
            staged,
            slot_map,
            pk_index_name,
            recompiled_indexes,
            res,
        ) {
            Ok(new_tid) => {
                self.release_savepoint(sp);
                Ok(new_tid)
            }
            Err(e) => {
                self.rollback_to(sp);
                Err(e)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn rewrite_table_inner(
        &mut self,
        old_tid: TableId,
        new_columns: Vec<ColumnDef>,
        new_primary_key: Vec<ColumnId>,
        mut new_constraints: TableConstraints,
        staged: crate::txn::spill::RowSpillBuffer,
        slot_map: &rizzdb_core::FxMap<ColumnId, ColumnId>,
        pk_index_name: Option<String>,
        recompiled_indexes: &rizzdb_core::FxMap<IndexId, IndexKind>,
        res: &dyn rizzdb_core::ctx::Resources,
    ) -> Result<TableId> {
        let (
            _old_def,
            old_idx_defs,
            new_def,
            new_indexes,
            next_table_after,
            next_index_after,
            incoming_fks,
        ) = {
            let store = self.catalog_view();
            let ver = self.effective_catalog_version();
            let old_def = store.catalog.table_def(ver, old_tid)?.clone();
            let mut next_tid = self.next_staged_table_id();
            let new_table_id = TableId::new(next_tid);
            if !new_table_id.is_staged() {
                return Err(Error::InvalidSchema {
                    kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                    message: "too many staged tables".to_owned(),
                });
            }
            next_tid = next_tid
                .checked_add(1)
                .ok_or_else(|| Error::InvalidSchema {
                    kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                    message: "table id overflow".to_owned(),
                })?;
            let mut next_idx = self.next_staged_index_id() as usize;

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

            // Remap self-referencing FKs on this table from old_tid -> new_table_id.
            for fk in &mut new_constraints.foreign_keys {
                if fk.parent_table == old_tid {
                    fk.parent_table = new_table_id;
                    fk.parent_columns = fk
                        .parent_columns
                        .iter()
                        .map(|c| *slot_map.get(c).expect("FK parent column is live"))
                        .collect();
                }
            }

            // Collect incoming FKs from other tables referencing `old_tid`.
            let mut incoming_fks: Vec<(TableId, Vec<rizzdb_core::ForeignKeyConstraint>)> =
                Vec::new();
            for other in store.catalog.live_tables(ver) {
                if other.id == old_tid {
                    continue;
                }
                let remapped: Vec<rizzdb_core::ForeignKeyConstraint> = other
                    .constraints
                    .foreign_keys
                    .iter()
                    .filter(|fk| fk.parent_table == old_tid)
                    .map(|fk| {
                        let mut c = fk.clone();
                        c.parent_table = new_table_id;
                        c.parent_columns = fk
                            .parent_columns
                            .iter()
                            .map(|pc| *slot_map.get(pc).expect("FK parent column is live"))
                            .collect();
                        c
                    })
                    .collect();
                if !remapped.is_empty() {
                    incoming_fks.push((other.id, remapped));
                }
            }

            let new_pk_index_id = if new_primary_key.is_empty() {
                None
            } else {
                let id =
                    IndexId::new(u32::try_from(next_idx).map_err(|_| Error::InvalidSchema {
                        kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                        message: "too many indexes".to_owned(),
                    })?);
                next_idx += 1;
                Some(id)
            };

            let new_def = TableDef {
                id: new_table_id,
                name: old_def.name.clone(),
                columns: new_columns,
                primary_key: new_primary_key.clone(),
                primary_key_index: new_pk_index_id,
                storage: old_def.storage,
                evolution: rizzdb_core::Evolution::default(),
                constraints: new_constraints,
            };
            new_def.validate()?;

            let mut new_indexes: Vec<IndexDef> = Vec::new();
            if let Some(pk_idx_id) = new_pk_index_id {
                let pk_name = pk_index_name.unwrap_or_else(|| {
                    old_def
                        .primary_key_index
                        .and_then(|old_pk| {
                            old_idx_defs
                                .iter()
                                .find(|ix| ix.id == old_pk)
                                .map(|ix| ix.name.clone())
                        })
                        .unwrap_or_else(|| format!("{}_pkey", old_def.name.name()))
                });
                let pk_idx = IndexDef {
                    id: pk_idx_id,
                    name: pk_name,
                    table: new_table_id,
                    kind: IndexKind::ordered_plain(
                        new_primary_key.clone(),
                        vec![false; new_primary_key.len()],
                        true,
                    ),
                };
                pk_idx.validate(&new_def)?;
                new_indexes.push(pk_idx);
            }

            let mut col_remap: Vec<Option<ColumnId>> = vec![None; old_def.columns.len()];
            for (&old_c, &new_c) in slot_map {
                if let Some(slot) = col_remap.get_mut(old_c.index()) {
                    *slot = Some(new_c);
                }
            }

            // Rebuild all non-PK live secondary indexes mapped to the new column slots.
            for old_idx in &old_idx_defs {
                if old_def.primary_key_index == Some(old_idx.id) {
                    continue;
                }
                if store.catalog.index_failed(ver, old_idx.id).is_some() {
                    continue;
                }
                let remap = |c: ColumnId| *slot_map.get(&c).expect("index column is live");
                let new_idx_id =
                    IndexId::new(u32::try_from(next_idx).map_err(|_| Error::InvalidSchema {
                        kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                        message: "too many indexes".to_owned(),
                    })?);
                next_idx += 1;
                let kind = if let Some(recompiled) = recompiled_indexes.get(&old_idx.id) {
                    recompiled.clone()
                } else {
                    match &old_idx.kind {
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
                    }
                };
                let new_idx = IndexDef {
                    id: new_idx_id,
                    name: old_idx.name.clone(),
                    table: new_table_id,
                    kind,
                };
                new_idx.validate(&new_def)?;
                new_indexes.push(new_idx);
            }

            (
                old_def,
                old_idx_defs,
                new_def,
                new_indexes,
                next_tid,
                u32::try_from(next_idx).map_err(|_| Error::InvalidSchema {
                    kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                    message: "too many indexes".to_owned(),
                })?,
                incoming_fks,
            )
        };

        // Discard any uncommitted writes / own_keys / indexes buffered for `old_tid`.
        self.discard_uncommitted_table_writes(old_tid)?;

        // Build ephemeral replacement table with all ordered indexes ready before staging DDL.
        let new_table_id = new_def.id;
        let ephemeral = Arc::new(Table::new(
            new_table_id,
            Arc::new(crate::table::EphemeralTable::new(
                &new_def,
                self.snapshot.read_ts,
            )),
            None,
        ));
        for idx_def in &new_indexes {
            if idx_def.is_ordered() {
                ephemeral
                    .sink
                    .index_added(idx_def, &new_def, self.snapshot.read_ts)?;
                ephemeral.sink.index_backfilled(idx_def.id);
                ephemeral.sink.set_index_complete(idx_def.id);
            }
        }

        let index_map = Self::build_index_id_remap(&old_idx_defs, &new_indexes);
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

            for old_idx in &old_idx_defs {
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
                change: Lifecycle::DropTable(old_tid),
            });
            s.ops.push(CatalogChange::DropTable { table: old_tid });

            s.created_tables.insert(new_table_id);
            if let Some(m) = mark.as_mut() {
                m.added_created_tables.push(new_table_id);
            }
            s.overlay.add_table(
                CatalogEntry {
                    commit_ts: read_ts,
                    version: next_ver,
                    def: Arc::new(new_def.clone()),
                },
                ephemeral,
            );
            let mut new_indexes_iter = new_indexes.into_iter();
            if new_def.primary_key_index.is_some() {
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
                    table: new_def,
                    indexes: vec![pk_idx],
                });
            } else {
                s.ops.push(CatalogChange::CreateTable(new_def));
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
        if let Some(m) = mark {
            self.state.undo.push(UndoEntry::Ddl(m));
        }

        // Remap incoming FKs on other tables from `old_tid` to `new_table_id`.
        for (child_tid, remapped_fks) in incoming_fks {
            let _ = self.stage_alter_table(
                child_tid,
                SchemaChange::DropForeignKeysReferencing {
                    parent_table: old_tid,
                },
            )?;
            for fk in remapped_fks {
                let _ = self.stage_alter_table(child_tid, SchemaChange::AddForeignKey { fk })?;
            }
        }

        // Remap ViewDef.deps referencing (old_tid, old_cid) -> (new_table_id, new_cid).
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
                        && *table_id == old_tid
                    {
                        *table_id = new_table_id;
                        if let Some(cid) = column_id
                            && let Some(&new_cid) = slot_map.get(cid)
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

        // Remap SequenceDef.owned_by_id referencing (old_tid, old_cid) -> (new_table_id, new_cid).
        let seqs_to_remap: Vec<rizzdb_core::SequenceDef> = self
            .live_sequences()
            .into_iter()
            .filter_map(|seq| {
                if let Some((tid, old_cid)) = seq.owned_by_id
                    && tid == old_tid
                {
                    let mut updated = (*seq).clone();
                    updated.owned_by_id = slot_map
                        .get(&old_cid)
                        .map(|&new_cid| (new_table_id, new_cid));
                    return Some(updated);
                }
                None
            })
            .collect();
        for updated_seq in seqs_to_remap {
            self.alter_sequence(updated_seq)?;
        }
        self.remap_comments_for_table(old_tid, new_table_id, slot_map, &index_map)?;

        // Re-insert all converted rows from the bounded spill buffer into the new table
        // (enforces PK/UNIQUE and populates indexes), obeying cooperative cancellation.
        staged.for_each_row(|vals| {
            res.check_cancel()?;
            let _ = self.insert(new_table_id, Row::new(vals))?;
            Ok(())
        })?;

        Ok(new_table_id)
    }
}
