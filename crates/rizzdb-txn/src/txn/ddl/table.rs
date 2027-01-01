//! Transactional table and index DDL (`CREATE`/`DROP TABLE`, `CREATE`/`DROP INDEX`).

use super::*;

impl<'e> Txn<'e> {
    /// Stages `CREATE TABLE` (with optional inline `UNIQUE` ordered indexes) inside this
    /// transaction (`ADR-0060`). Visible immediately to subsequent statements in this transaction
    /// and rolled back completely on `ROLLBACK` or `ROLLBACK TO SAVEPOINT`.
    pub fn create_table_with_unique_indexes(
        &mut self,
        input: TableDefInput,
        storage_override: Option<TableStorage>,
        constraints: TableConstraints,
        unique_indexes: Vec<(String, Vec<ColumnId>)>,
        if_not_exists: bool,
    ) -> Result<Option<TableId>> {
        self.create_table_with_named_pk_and_unique_indexes(
            input,
            storage_override,
            constraints,
            None,
            unique_indexes,
            if_not_exists,
        )
    }

    /// Like [`Self::create_table_with_unique_indexes`], but honors an optional explicit
    /// `PRIMARY KEY` index/constraint name (already schema-scoped by the caller).
    pub fn create_table_with_named_pk_and_unique_indexes(
        &mut self,
        input: TableDefInput,
        storage_override: Option<TableStorage>,
        mut constraints: TableConstraints,
        primary_key_name: Option<String>,
        unique_indexes: Vec<(String, Vec<ColumnId>)>,
        if_not_exists: bool,
    ) -> Result<Option<TableId>> {
        self.writable()?;
        self.enter()?;
        let storage = if let Some(explicit) = storage_override {
            explicit
        } else if self.engine.config.row_storage == RowStorage::Column
            || self
                .engine
                .config
                .column_primary_tables
                .contains(&input.name)
        {
            TableStorage::Column
        } else if self.engine.config.row_storage == RowStorage::Lsm {
            TableStorage::Lsm
        } else {
            TableStorage::Reference
        };
        let (def, index_defs) = {
            let store = self.catalog_view();
            let ver = self.effective_catalog_version();
            let next_tid = self.state.staged_ddl.as_ref().map_or_else(
                || {
                    store
                        .catalog
                        .tables
                        .iter()
                        .take_while(|e| e.version <= ver)
                        .map(|e| e.def.id.get().saturating_add(1))
                        .max()
                        .unwrap_or(0)
                },
                |s| s.next_table_id,
            );
            let id = TableId::new(next_tid);
            for fk in &mut constraints.foreign_keys {
                if fk.parent_table == rizzdb_core::ForeignKeyConstraint::SELF_TABLE_SENTINEL {
                    fk.parent_table = id;
                }
            }
            let base_idx = self.state.staged_ddl.as_ref().map_or_else(
                || {
                    store
                        .catalog
                        .indexes
                        .iter()
                        .take_while(|e| e.version <= ver)
                        .map(|e| e.def.id.get().saturating_add(1))
                        .max()
                        .unwrap_or(0) as usize
                },
                |s| s.next_index_id as usize,
            );
            let has_pk = !input.primary_key.is_empty();
            let pk_offset = usize::from(has_pk);
            let primary_key_index = if has_pk {
                Some(IndexId::new(u32::try_from(base_idx).map_err(|_| {
                    Error::InvalidSchema {
                        kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                        message: "too many indexes".to_owned(),
                    }
                })?))
            } else {
                None
            };
            let def = TableDef {
                id,
                name: input.name,
                columns: input.columns,
                primary_key: input.primary_key,
                primary_key_index,
                storage,
                evolution: Default::default(),
                constraints,
            };
            def.validate()?;
            for col in &def.columns {
                if let Some(eid) = col.data_type.enum_type_id()
                    && store.catalog.enum_def(ver, eid).is_none()
                {
                    return Err(Error::InvalidSchema {
                        kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                        message: format!(
                            "column '{}' references unknown or dropped enum type {eid}",
                            col.name
                        ),
                    });
                }
            }
            let (target_schema, _) = rizzdb_core::split_schema_name(&def.name);
            if !store.catalog.schema_exists(ver, target_schema) {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::InvalidSchemaName,
                    message: format!("schema \"{target_schema}\" does not exist"),
                });
            }
            if store.catalog.table_by_name(ver, &def.name).is_ok()
                || store.catalog.view_by_name(ver, &def.name).is_some()
                || store.catalog.sequence_by_name(ver, &def.name).is_some()
            {
                if if_not_exists {
                    return Ok(None);
                }
                return Err(Error::TableExists { name: def.name });
            }
            #[cfg(feature = "testing")]
            if def.storage.is_lsm() && self.engine.config.row_storage == RowStorage::Reference {
                return Err(lsm_unsupported(&def.name));
            }
            #[cfg(not(feature = "testing"))]
            if !def.storage.is_lsm() {
                return Err(crate::open::reference_unsupported(&def.name));
            }
            if pk_offset + unique_indexes.len() > usize::from(u16::MAX) {
                return Err(Error::InvalidSchema {
                    kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                    message: format!(
                        "table {:?} exceeds maximum of {} ordered indexes",
                        def.name,
                        u16::MAX
                    ),
                });
            }
            let mut index_defs: Vec<IndexDef> = Vec::with_capacity(1 + unique_indexes.len());
            let mut seen_names = BTreeSet::new();
            let name_taken = |cand: &str| store.catalog.index_by_name(ver, cand).is_some();
            if let Some(pk_id) = primary_key_index {
                let pk_name = if let Some(explicit) = primary_key_name {
                    if name_taken(&explicit) {
                        return Err(Error::TableExists { name: explicit });
                    }
                    explicit
                } else {
                    let mut cand_pk = format!("{}_pkey", def.name);
                    if name_taken(&cand_pk) || unique_indexes.iter().any(|(n, _)| n == &cand_pk) {
                        let mut suffix = 1u64;
                        loop {
                            let cand = format!("{}_pkey{suffix}", def.name);
                            if !name_taken(&cand) && !unique_indexes.iter().any(|(n, _)| n == &cand)
                            {
                                cand_pk = cand;
                                break;
                            }
                            suffix += 1;
                        }
                    }
                    cand_pk
                };
                let pk_def = IndexDef {
                    id: pk_id,
                    name: pk_name.clone(),
                    table: id,
                    kind: IndexKind::ordered_plain(
                        def.primary_key.clone(),
                        vec![false; def.primary_key.len()],
                        true,
                    ),
                };
                pk_def.validate(&def)?;
                seen_names.insert(pk_name);
                index_defs.push(pk_def);
            }
            for (offset, (idx_name, cols)) in unique_indexes.into_iter().enumerate() {
                let idx_id =
                    IndexId::new(u32::try_from(base_idx + pk_offset + offset).map_err(|_| {
                        Error::InvalidSchema {
                            kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                            message: "too many indexes".to_owned(),
                        }
                    })?);
                let desc = vec![false; cols.len()];
                let idx_def = IndexDef {
                    id: idx_id,
                    name: idx_name,
                    table: id,
                    kind: IndexKind::ordered_plain(cols, desc, true),
                };
                idx_def.validate(&def)?;
                if !seen_names.insert(idx_def.name.clone()) || name_taken(&idx_def.name) {
                    return Err(Error::TableExists { name: idx_def.name });
                }
                index_defs.push(idx_def);
            }
            // Validate foreign keys against the transaction's effective catalog (so tables
            // created earlier in the same transaction can be referenced).
            for fk in &def.constraints.foreign_keys {
                let mut target_sorted = fk.parent_columns.clone();
                target_sorted.sort();
                if fk.parent_table == id {
                    let mut pk_sorted = def.primary_key.clone();
                    pk_sorted.sort();
                    let matches_pk = def.has_primary_key() && pk_sorted == target_sorted;
                    let matches_unique = !matches_pk
                        && index_defs.iter().any(|ix| {
                            let Some(mut cols) = ix
                                .is_constraint_eligible_unique()
                                .then(|| ix.plain_full_ordered_columns())
                                .flatten()
                            else {
                                return false;
                            };
                            cols.sort();
                            cols == target_sorted
                        });
                    if !matches_pk && !matches_unique {
                        return Err(Error::InvalidSchema {
                            kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                            message: format!(
                                "foreign key on {:?} requires a primary key or unique index on referenced columns",
                                def.name
                            ),
                        });
                    }
                    continue;
                }
                let parent_def = store.catalog.table_def(ver, fk.parent_table)?;
                let mut pk_sorted = parent_def.primary_key.clone();
                pk_sorted.sort();
                let matches_pk = parent_def.has_primary_key() && pk_sorted == target_sorted;
                let matches_ready_unique = !matches_pk
                    && store
                        .catalog
                        .ordered_indexes_of(ver, fk.parent_table)
                        .into_iter()
                        .any(|ix| {
                            let is_staged_unique = self
                                .state
                                .staged_ddl
                                .as_ref()
                                .is_some_and(|s| s.is_staged_unique_index(ix.id));
                            if !ix.is_constraint_eligible_unique()
                                || (store.catalog.index_ready(ver, ix.id).is_none()
                                    && !is_staged_unique)
                            {
                                return false;
                            }
                            let Some(mut cols) = ix.plain_full_ordered_columns() else {
                                return false;
                            };
                            cols.sort();
                            cols == target_sorted
                        });
                if !matches_pk && !matches_ready_unique {
                    return Err(Error::InvalidSchema {
                        kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                        message: format!(
                            "foreign key on {:?} requires a primary key or ready unique index on referenced table {:?}",
                            def.name, parent_def.name
                        ),
                    });
                }
            }
            (def, index_defs)
        };

        let id = def.id;
        let ephemeral = Arc::new(Table::new(
            id,
            Arc::new(crate::table::EphemeralTable::new(
                &def,
                self.snapshot.read_ts,
            )),
            None,
        ));
        for idx_def in &index_defs {
            ephemeral
                .sink
                .index_added(idx_def, &def, self.snapshot.read_ts)?;
            ephemeral.sink.index_backfilled(idx_def.id);
            ephemeral.sink.set_index_complete(idx_def.id);
        }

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
        s.next_table_id = id.get() + 1;
        s.next_index_id += u32::try_from(index_defs.len()).expect("index count fits u32");
        s.created_tables.insert(id);
        s.overlay.add_table(
            CatalogEntry {
                commit_ts: read_ts,
                version: next_ver,
                def: std::sync::Arc::new(def.clone()),
            },
            ephemeral,
        );
        for idx_def in &index_defs {
            s.overlay.catalog.add_index(IndexEntry {
                commit_ts: read_ts,
                version: next_ver,
                def: idx_def.clone(),
            });
            s.overlay.catalog.add_lifecycle(LifecycleEntry {
                commit_ts: read_ts,
                version: next_ver,
                change: Lifecycle::IndexReady(idx_def.id),
            });
        }
        let change = if index_defs.is_empty() {
            CatalogChange::CreateTable(def)
        } else {
            CatalogChange::CreateTableWithIndexes {
                table: def,
                indexes: index_defs,
            }
        };
        s.ops.push(change);
        if let Some(m) = mark.as_mut() {
            m.added_created_tables.push(id);
            self.state.undo.push(UndoEntry::Ddl(mark.expect("some")));
        }
        Ok(Some(id))
    }

    /// Stages `CREATE [UNIQUE] INDEX` (ordered, bitmap, fulltext, or JSON-bitmap) inside this
    /// transaction (`ADR-0060`).
    ///
    /// For `UNIQUE` ordered indexes, validates all visible rows (committed + own writes)
    /// immediately and records committed unique tuples so subsequent writes in the same
    /// transaction enforce uniqueness before commit.
    pub fn create_index_def(
        &mut self,
        name: &str,
        table: TableId,
        kind: IndexKind,
        if_not_exists: bool,
    ) -> Result<Option<IndexId>> {
        self.writable()?;
        self.enter()?;
        self.prepare_for_staged_ddl()?;
        let (table_def, idx_def, is_created_in_txn) = {
            let store = self.catalog_view();
            let ver = self.effective_catalog_version();
            let table_def = store.catalog.table_def(ver, table)?.clone();
            let name_taken = store.catalog.index_by_name(ver, name).is_some();
            if name_taken && if_not_exists {
                return Ok(None);
            }
            let next_idx = self.state.staged_ddl.as_ref().map_or_else(
                || {
                    store
                        .catalog
                        .indexes
                        .iter()
                        .take_while(|e| e.version <= ver)
                        .map(|e| e.def.id.get().saturating_add(1))
                        .max()
                        .unwrap_or(0)
                },
                |s| s.next_index_id,
            );
            let idx_def = IndexDef {
                id: IndexId::new(next_idx),
                name: name.to_owned(),
                table,
                kind,
            };
            idx_def.validate(&table_def)?;
            if name_taken {
                return Err(Error::TableExists {
                    name: name.to_owned(),
                });
            }
            if idx_def.is_ordered() {
                let staged_ordered: usize = self.state.staged_ddl.as_ref().map_or(0, |s| {
                    s.ops
                        .iter()
                        .map(|op| match op {
                            CatalogChange::CreateIndex(d) if d.table == table && d.is_ordered() => {
                                1
                            }
                            CatalogChange::CreateTableWithIndexes { table: t, indexes }
                                if t.id == table =>
                            {
                                indexes.iter().filter(|d| d.is_ordered()).count()
                            }
                            _ => 0,
                        })
                        .sum()
                });
                let committed_ordered = store.catalog.ordered_indexes_of(ver, table).len();
                let attached_trees = store
                    .tables
                    .get(&table)
                    .and_then(|h| h.storage())
                    .map_or(0, |lsm| lsm.index_tree_count());
                if committed_ordered.saturating_add(staged_ordered) >= usize::from(u16::MAX)
                    || attached_trees.saturating_add(staged_ordered) >= usize::from(u16::MAX)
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
            }
            let is_created = self
                .state
                .staged_ddl
                .as_ref()
                .is_some_and(|s| s.created_tables.contains(&table));
            (table_def, idx_def, is_created)
        };

        // For ordered indexes, validate key length bounds (and uniqueness when unique) over all
        // visible rows (committed snapshot overlaid with uncommitted writes in this transaction)
        // by streaming only the indexed columns in bounded chunks rather than materializing the
        // full table in memory.
        let mut committed_unique_tuples: Vec<(Key, RowId)> = Vec::new();
        let mut scan_guard = rizzdb_core::MemoryGuard::empty(
            Arc::clone(&self.engine.lsm_env.memory),
            rizzdb_core::MemoryClass::TxnSpill,
        );
        let mut retained_unique_bytes: usize = 0;
        if idx_def.is_ordered() {
            let ix = OrderedIx::new(&idx_def, &table_def);
            if idx_def.is_unique()
                || ix.has_variable_key_column()
                || ix.is_partial()
                || ix.has_expressions()
            {
                self.check_cancel()?;
                let unique_budget = usize::try_from(
                    self.engine
                        .config
                        .lsm
                        .write_buffer_bytes()
                        .min(64 * 1024 * 1024),
                )
                .unwrap_or(64 * 1024 * 1024);
                self.check_staged_ddl_op_limit()?;
                let mut unique_used: usize = self
                    .state
                    .staged_ddl
                    .as_deref()
                    .map_or(0, |s| s.staged_unique_bytes);
                let mut seen: FxSet<Key> = FxSet::new();

                if !is_created_in_txn {
                    let ref_cols = ix.referenced_columns();
                    let reader = self.reader_of(table);
                    let mut cursor = reader.scan(
                        self.snapshot.read_ts,
                        crate::table::ScanRequest::columns(
                            crate::RowIdRange::all(),
                            &table_def,
                            ref_cols,
                            &[],
                        ),
                    )?;
                    let batch_size = self.engine.work_batch().max(1_024);
                    let mut row_buf = vec![Value::Null; table_def.columns.len()];
                    loop {
                        self.check_cancel()?;
                        let chunk = cursor.next_chunk(batch_size)?;
                        let batch = chunk
                            .fetched
                            .into_batch()
                            .expect("a projected scan returns a batch");
                        for (j, &rid) in batch.row_ids.iter().enumerate() {
                            if (j & 0xFF) == 0 {
                                self.check_cancel()?;
                            }
                            if self
                                .state
                                .overlay
                                .unspilled_writes()
                                .contains_key(&(table, rid))
                            {
                                continue;
                            }
                            for (pos, &col_id) in ref_cols.iter().enumerate() {
                                row_buf[col_id.index()] = batch.columns[pos].get(j);
                            }
                            let Some(tuple) = ix.eval_slice(&row_buf)? else {
                                continue;
                            };
                            if ix.has_variable_key_column() {
                                Key::check_index_entry_len(ix.cols(), &tuple)?;
                            }
                            if !idx_def.is_unique()
                                || tuple.iter().any(|v| matches!(v, Value::Null))
                            {
                                continue;
                            }
                            let prefix = Key::encode_index_prefix(ix.cols(), &tuple)?;
                            let entry_bytes = prefix.as_bytes().len().saturating_mul(2) + 128;
                            unique_used = unique_used.saturating_add(entry_bytes);
                            if unique_used > unique_budget {
                                return Err(Error::MemoryBudgetExceeded {
                                    used: unique_used,
                                    budget: unique_budget,
                                });
                            }
                            if !scan_guard.try_grow(entry_bytes as u64) {
                                return Err(scan_guard.budget_exceeded_error(entry_bytes as u64));
                            }
                            if !seen.insert(prefix.clone()) {
                                return Err(Error::UniqueViolation {
                                    table,
                                    index: idx_def.id,
                                });
                            }
                            retained_unique_bytes = retained_unique_bytes
                                .saturating_add(prefix.as_bytes().len().saturating_add(64));
                            committed_unique_tuples.push((prefix, rid));
                        }
                        if !chunk.more {
                            break;
                        }
                    }
                }

                for (idx, ((_, _), op)) in self
                    .state
                    .overlay
                    .unspilled_writes()
                    .range((table, RowId::new(0))..)
                    .take_while(|((wt, _), _)| *wt == table)
                    .enumerate()
                {
                    if (idx & 0xFF) == 0 {
                        self.check_cancel()?;
                    }
                    let row = match op {
                        WriteOp::Insert(row)
                        | WriteOp::Update(row, _)
                        | WriteOp::Patch(row, ..) => row,
                        WriteOp::Delete(..) | WriteOp::Cancelled => continue,
                    };
                    // blob-budget: DDL index backfill runs outside query ReadBudget
                    let resolved = crate::blobs::resolve_row_slots(
                        row,
                        ix.referenced_columns(),
                        self.engine.blob_reader.as_ref(),
                    )?;
                    ix.check_row_key_len(&table_def, &resolved)?;
                    if !idx_def.is_unique() {
                        continue;
                    }
                    let Some((prefix, null)) = ix.eval_prefix(&table_def, &resolved)? else {
                        continue;
                    };
                    if null {
                        continue;
                    }
                    let entry_bytes = prefix.as_bytes().len() + 64;
                    unique_used = unique_used.saturating_add(entry_bytes);
                    if unique_used > unique_budget {
                        return Err(Error::MemoryBudgetExceeded {
                            used: unique_used,
                            budget: unique_budget,
                        });
                    }
                    if !scan_guard.try_grow(entry_bytes as u64) {
                        return Err(scan_guard.budget_exceeded_error(entry_bytes as u64));
                    }
                    if !seen.insert(prefix) {
                        return Err(Error::UniqueViolation {
                            table,
                            index: idx_def.id,
                        });
                    }
                }
                // Drop `seen` and shrink `scan_guard` to only the retained `committed_unique_tuples`
                // bytes before transferring ownership to `StagedCatalog::staged_unique_guard`.
                drop(seen);
                let _ = scan_guard.try_resize(retained_unique_bytes as u64);
            }
        }

        // Collect own-write rows and committed pre-images for any rows already buffered on `table`
        // so `self.state.indexes` tracks their unique tuples and `OldEntry` tombstones across future
        // writes, savepoints, and commit (`ADR-0060`). Resolve out-of-row blobs across *all* unique
        // ordered indexes on `table` (existing + new) because `record_with_undo` below replaces the
        // full per-row tuple list for every unique index on `table`.
        let own_rows_for_index: Vec<(RowId, Row)> = if idx_def.is_ordered() && idx_def.is_unique() {
            let mut resolve_cols: Vec<ColumnId> = OrderedIx::new(&idx_def, &table_def)
                .referenced_columns()
                .to_vec();
            for existing in self.ordered_of(table)?.iter().filter(|ix| ix.unique) {
                for &col in existing.referenced_columns() {
                    if !resolve_cols.contains(&col) {
                        resolve_cols.push(col);
                    }
                }
            }
            let mut out = Vec::new();
            for ((_, rid), op) in self
                .state
                .overlay
                .unspilled_writes()
                .range((table, RowId::new(0))..)
                .take_while(|((wt, _), _)| *wt == table)
            {
                let row = match op {
                    WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) => row,
                    WriteOp::Delete(..) | WriteOp::Cancelled => continue,
                };
                // blob-budget: DDL index backfill runs outside query ReadBudget
                let resolved = crate::blobs::resolve_row_slots(
                    row,
                    &resolve_cols,
                    self.engine.blob_reader.as_ref(),
                )?;
                out.push((*rid, resolved.into_owned()));
            }
            out
        } else {
            Vec::new()
        };
        let committed_old_for_index: Vec<(RowId, Vec<rizzdb_index::ordered::OldEntry>)> =
            if idx_def.is_ordered() && !is_created_in_txn {
                let ix = OrderedIx::new(&idx_def, &table_def);
                let ix_cols: Vec<ColumnId> = ix.referenced_columns().to_vec();
                let authority = self.catalog_view().table(table).clone();
                let mut entries = Vec::new();
                for ((_, rid), op) in self
                    .state
                    .overlay
                    .unspilled_writes()
                    .range((table, RowId::new(0))..)
                    .take_while(|((wt, _), _)| *wt == table)
                {
                    if matches!(op, WriteOp::Insert(_))
                        || self.state.indexes.has_old_for(table, *rid, ix.id)
                    {
                        continue;
                    }
                    if let Some(base_row) = authority.reader.get(self.snapshot.read_ts, *rid)? {
                        let conformed = table_def.conform(&base_row);
                        // blob-budget: DDL index backfill runs outside query ReadBudget
                        let resolved = crate::blobs::resolve_row_slots(
                            &conformed,
                            &ix_cols,
                            self.engine.blob_reader.as_ref(),
                        )?;
                        let old = rizzdb_index::ordered::old_entries(
                            std::slice::from_ref(&ix),
                            &table_def,
                            &resolved,
                            *rid,
                        )?;
                        if !old.is_empty() {
                            entries.push((*rid, old));
                        }
                    }
                }
                entries
            } else {
                Vec::new()
            };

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

        let mut attached_ephemeral = None;
        if is_created_in_txn && idx_def.is_ordered() {
            let ephemeral = s.overlay.table(table);
            ephemeral.sink.index_added(&idx_def, &table_def, read_ts)?;
            ephemeral.sink.index_backfilled(idx_def.id);
            ephemeral.sink.set_index_complete(idx_def.id);
            attached_ephemeral = Some((table, idx_def.id));
        }

        let next_ver = s.version.next();
        s.version = next_ver;
        s.next_index_id = idx_def.id.get() + 1;
        s.overlay.catalog.add_index(IndexEntry {
            commit_ts: read_ts,
            version: next_ver,
            def: idx_def.clone(),
        });
        s.ops.push(CatalogChange::CreateIndex(idx_def.clone()));
        if is_created_in_txn && idx_def.is_ordered() {
            s.overlay.catalog.add_lifecycle(LifecycleEntry {
                commit_ts: read_ts,
                version: next_ver,
                change: Lifecycle::IndexReady(idx_def.id),
            });
            s.ops.push(CatalogChange::IndexReady { index: idx_def.id });
        }
        let mut added_unique_table = None;
        let mut added_unique_index = None;
        if !is_created_in_txn && idx_def.is_ordered() {
            let ix = OrderedIx::new(&idx_def, &table_def);
            if idx_def.is_unique() || ix.has_variable_key_column() {
                if s.unique_index_tables.insert(table) {
                    added_unique_table = Some(table);
                }
                if idx_def.is_unique() && !committed_unique_tuples.is_empty() {
                    added_unique_index = Some(idx_def.id);
                    for (prefix, owner) in committed_unique_tuples {
                        let entry_bytes = prefix.as_bytes().len().saturating_add(64);
                        if s.staged_unique_existing
                            .insert((idx_def.id, prefix), owner)
                            .is_none()
                        {
                            s.staged_unique_bytes =
                                s.staged_unique_bytes.saturating_add(entry_bytes);
                        }
                    }
                    s.staged_unique_guard.absorb(scan_guard);
                    let _ = s
                        .staged_unique_guard
                        .try_resize(s.staged_unique_bytes as u64);
                } else {
                    drop(scan_guard);
                }
            }
        }
        if let Some(m) = mark.as_mut() {
            m.added_unique_table = added_unique_table;
            m.added_unique_index = added_unique_index;
            m.attached_ephemeral_index = attached_ephemeral;
            self.state.undo.push(UndoEntry::Ddl(mark.expect("some")));
        }

        // Refresh `self.state.indexes` for any uncommitted rows already in `self.state.writes` on `table` so
        // uniqueness checks for subsequent writes in this transaction see them.
        if !own_rows_for_index.is_empty() && idx_def.is_unique() {
            let ixs = self.ordered_of(table)?;
            for (rid, row) in own_rows_for_index {
                let mut w = rizzdb_index::ordered::IndexWrite::default();
                for ix in ixs.iter().filter(|ix| ix.unique) {
                    if let Some((prefix, null)) = ix.eval_prefix(&table_def, &row)?
                        && !null
                    {
                        w.tuples.push((ix.id, prefix));
                        if let Some(flag) = self.state.indexes.probe_flag(table, rid, ix.id) {
                            w.probes.push((ix.id, flag));
                        } else if is_created_in_txn {
                            w.probes.push((ix.id, true));
                        }
                    }
                }
                self.state.indexes.record_with_undo(
                    table,
                    rid,
                    w,
                    !self.state.savepoints.is_empty(),
                );
            }
        }
        // Record committed pre-images for all buffered updates/patches/deletes on `table` so
        // `TxnIndexes::deltas` emits tombstones and `tuples.freed` for the newly created index.
        for (rid, old) in committed_old_for_index {
            self.state
                .indexes
                .merge_old_entries_with_undo(table, rid, old, record_undo);
        }
        Ok(Some(idx_def.id))
    }

    /// Stages `DROP INDEX` inside this transaction (`ADR-0060`).
    pub fn drop_index(&mut self, index: IndexId) -> Result<()> {
        self.drop_index_with_failure(index, None)
    }

    /// Stages `DROP INDEX` with an optional online unique-build failure reason recorded atomically
    /// when the build auto-drops (`docs/internals/indexes-and-segments.md` decision 5).
    pub(crate) fn drop_index_with_failure(
        &mut self,
        index: IndexId,
        auto_failure: Option<Error>,
    ) -> Result<()> {
        self.writable()?;
        self.enter()?;
        let (index_table, index_name) = {
            let store = self.catalog_view();
            let ver = self.effective_catalog_version();
            let def = store.catalog.index_def(ver, index)?;
            if store.catalog.index_dropped(ver, index) {
                return Err(Error::UnknownIndex { index });
            }
            if let Ok(table_def) = store.catalog.table_def(ver, def.table)
                && table_def.primary_key_index == Some(index)
            {
                return Err(Error::InvalidSchema {
                    kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                    message: format!(
                        "cannot drop primary key index {:?} of table {:?}",
                        def.name, table_def.name
                    ),
                });
            }
            if def.is_unique()
                && let Some((table, constraint)) =
                    crate::ddl::unique_index_has_fk_dependent(&store.catalog, ver, def)
            {
                return Err(Error::foreign_key_violation(table, constraint));
            }
            (def.table, def.name.clone())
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
        s.overlay.catalog.add_lifecycle(LifecycleEntry {
            commit_ts: read_ts,
            version: next_ver,
            change: Lifecycle::DropIndex(index),
        });
        s.ops.push(CatalogChange::DropIndex { index });
        if let Some(err) = auto_failure {
            s.drop_index_failure = Some((index, err));
        }
        if let Some(m) = mark {
            self.state.undo.push(UndoEntry::Ddl(m));
        }
        self.clear_index_comment(index)?;
        self.clear_constraint_comment(index_table, &index_name)?;
        Ok(())
    }

    /// Stages `DROP TABLE` (along with all its live indexes) inside this transaction (`ADR-0060`).
    /// Any uncommitted writes buffered for `table` in this transaction are discarded with undo
    /// entries so `ROLLBACK TO SAVEPOINT` restores them completely.
    /// Direct live views depending on `table` (or specifically on `(table, column)` when `column`
    /// is `Some`), via persisted [`rizzdb_core::ViewDep`] edges (`docs/internals/mvcc-and-transactions.md`).
    pub fn dependent_views_for_table(
        &self,
        table: TableId,
        column: Option<ColumnId>,
    ) -> Vec<String> {
        self.live_views()
            .into_iter()
            .filter(|v| {
                v.deps.iter().any(|d| match d {
                    rizzdb_core::ViewDep::Table {
                        table_id,
                        column_id,
                    } if *table_id == table => match column {
                        None => true,
                        Some(cid) => *column_id == Some(cid),
                    },
                    _ => false,
                })
            })
            .map(|v| v.name.clone())
            .collect()
    }

    /// Direct live views depending on `view_name` via [`rizzdb_core::ViewDep::View`].
    pub fn dependent_views_for_view(&self, view_name: &str) -> Vec<String> {
        self.live_views()
            .into_iter()
            .filter(|v| {
                v.deps.iter().any(|d| {
                    matches!(
                        d,
                        rizzdb_core::ViewDep::View { name }
                            if name.eq_ignore_ascii_case(view_name)
                    )
                })
            })
            .map(|v| v.name.clone())
            .collect()
    }

    /// Direct live views depending on `seq_name` via [`rizzdb_core::ViewDep::Sequence`].
    pub fn dependent_views_for_sequence(&self, seq_name: &str) -> Vec<String> {
        let canonical = {
            let (sch, bare) = rizzdb_core::parse_qualified_ident(seq_name);
            match sch {
                Some(s) => rizzdb_core::make_schema_key(&s, &bare),
                None => bare,
            }
        };
        let (seq_sch, seq_bare) = rizzdb_core::split_schema_name(&canonical);
        self.live_views()
            .into_iter()
            .filter(|v| {
                v.deps.iter().any(|d| {
                    if let rizzdb_core::ViewDep::Sequence { name } = d {
                        let (dsch, dbare) = rizzdb_core::parse_qualified_ident(name);
                        let dep_canon = match dsch {
                            Some(s) => rizzdb_core::make_schema_key(&s, &dbare),
                            None => dbare,
                        };
                        dep_canon.eq_ignore_ascii_case(&canonical)
                            || (seq_sch.eq_ignore_ascii_case("public")
                                && dep_canon.eq_ignore_ascii_case(seq_bare))
                    } else {
                        false
                    }
                })
            })
            .map(|v| v.name.clone())
            .collect()
    }

    /// Direct live views depending on `enum_id` via [`rizzdb_core::ViewDep::Enum`].
    pub fn dependent_views_for_enum(&self, enum_id: rizzdb_core::EnumTypeId) -> Vec<String> {
        self.live_views()
            .into_iter()
            .filter(|v| {
                v.deps
                    .iter()
                    .any(|d| matches!(d, rizzdb_core::ViewDep::Enum { id } if *id == enum_id))
            })
            .map(|v| v.name.clone())
            .collect()
    }

    /// Computes the transitive closure of live views depending on `seeds` (including `seeds`
    /// themselves, ordered so dependents follow their targets).
    pub fn transitive_dependent_views(&self, seeds: Vec<String>) -> Vec<String> {
        let all_views = self.live_views();
        let mut out: Vec<String> = Vec::new();
        let mut seen: rizzdb_core::FxSet<String> = rizzdb_core::FxSet::new();
        for s in seeds {
            let key = s.to_ascii_lowercase();
            if seen.insert(key) {
                out.push(s);
            }
        }
        let mut idx = 0usize;
        while idx < out.len() {
            let cur = out[idx].clone();
            idx += 1;
            for v in &all_views {
                let vkey = v.name.to_ascii_lowercase();
                if seen.contains(&vkey) {
                    continue;
                }
                if v.deps.iter().any(|d| {
                    matches!(
                        d,
                        rizzdb_core::ViewDep::View { name }
                            if name.eq_ignore_ascii_case(&cur)
                    )
                }) {
                    seen.insert(vkey);
                    out.push(v.name.clone());
                }
            }
        }
        out
    }

    /// Stages `DROP TABLE` (`RESTRICT`) inside this transaction (`ADR-0060`).
    pub fn drop_table(&mut self, table: TableId) -> Result<()> {
        self.drop_table_with_options(table, false)
    }

    /// Stages `DROP TABLE [CASCADE | RESTRICT]` inside this transaction (`ADR-0060`, `docs/internals/mvcc-and-transactions.md`).
    ///
    /// With `cascade == false`, refuses if any live view or external foreign-key constraint
    /// depends on `table`. With `cascade == true`, atomically drops all transitive dependent views
    /// and removes incoming foreign-key constraints from child tables before dropping `table`.
    pub fn drop_table_with_options(&mut self, table: TableId, cascade: bool) -> Result<()> {
        self.writable()?;
        self.enter()?;
        self.prepare_for_staged_ddl()?;
        let sp = self.savepoint();
        match self.drop_table_inner(table, cascade) {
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

    pub(super) fn drop_table_inner(&mut self, table: TableId, cascade: bool) -> Result<()> {
        self.writable()?;
        self.enter()?;
        // Read-only dependency check before any mutation.
        let (table_name, dep_views, fk_children, live_indexes, owned_sequences, seq_default_refs) = {
            let (table_name, fk_children, live_indexes) = {
                let store = self.catalog_view();
                let ver = self.effective_catalog_version();
                let def = store.catalog.table_def(ver, table)?;
                let table_name = def.name.clone();
                let mut fk_children: Vec<(TableId, String, String)> = Vec::new();
                for other in store.catalog.live_tables(ver) {
                    if other.id == table {
                        continue;
                    }
                    if let Some(fk) = other
                        .constraints
                        .foreign_keys
                        .iter()
                        .find(|fk| fk.parent_table == table)
                    {
                        let cname = fk
                            .name
                            .clone()
                            .unwrap_or_else(|| format!("{}_fkey", other.name));
                        fk_children.push((other.id, other.name.clone(), cname));
                    }
                }
                let live_indexes = store.catalog.live_indexes_of(ver, table);
                (table_name, fk_children, live_indexes)
            };
            let owned_sequences: Vec<String> = self
                .live_sequences()
                .into_iter()
                .filter(|seq| seq.is_owned_by_table(table, &table_name))
                .map(|seq| seq.name.clone())
                .collect();
            let mut seed_views = self.dependent_views_for_table(table, None);
            for sq in &owned_sequences {
                seed_views.extend(self.dependent_views_for_sequence(sq));
            }
            let dep_views = self.transitive_dependent_views(seed_views);
            let mut seq_default_refs: Vec<(TableId, ColumnId, String, String)> = Vec::new();
            if !owned_sequences.is_empty() {
                for other in self.live_tables() {
                    if other.id == table {
                        continue;
                    }
                    for (cid, col) in other.live_columns() {
                        if let Some(expr) = other.constraints.default_exprs.get(&cid)
                            && owned_sequences
                                .iter()
                                .any(|sq| default_expr_references_sequence(expr, sq))
                        {
                            seq_default_refs.push((
                                other.id,
                                cid,
                                other.name.clone(),
                                col.name.clone(),
                            ));
                        }
                    }
                }
            }
            (
                table_name,
                dep_views,
                fk_children,
                live_indexes,
                owned_sequences,
                seq_default_refs,
            )
        };
        if !cascade {
            if let Some(vname) = dep_views.first() {
                return Err(Error::DependentObjectsStillExist {
                    message: format!(
                        "cannot drop table \"{table_name}\" because view \"{vname}\" depends on it; use DROP TABLE ... CASCADE"
                    ),
                });
            }
            if let Some((_, child_name, constraint)) = fk_children.first() {
                return Err(Error::foreign_key_violation(
                    child_name.clone(),
                    constraint.clone(),
                ));
            }
            if let Some((_, _, other_tbl, other_col)) = seq_default_refs.first() {
                return Err(Error::DependentObjectsStillExist {
                    message: format!(
                        "cannot drop table \"{table_name}\" because default value for column \"{other_col}\" of table \"{other_tbl}\" depends on its owned sequence; use DROP TABLE ... CASCADE"
                    ),
                });
            }
        }

        // Cascade dependent views, incoming FK constraints, and owned-sequence defaults
        // atomically.
        if cascade {
            for vname in dep_views.into_iter().rev() {
                let _ = self.drop_view(&vname, true)?;
            }
            for (child_id, _, _) in fk_children {
                let _ = self.stage_alter_table(
                    child_id,
                    SchemaChange::DropForeignKeysReferencing {
                        parent_table: table,
                    },
                )?;
            }
            for (other_tid, other_cid, _, _) in seq_default_refs {
                let _ = self.stage_alter_table(
                    other_tid,
                    SchemaChange::DropColumnDefault { column: other_cid },
                )?;
            }
        }

        // Discard any uncommitted writes / own_keys / indexes for the dropped table via
        // undo-logged removals so `ROLLBACK TO SAVEPOINT` restores them cleanly.
        let table_rows: Vec<(RowId, Option<Key>)> = {
            let def = self.def_of(table)?.clone();
            self.state
                .overlay
                .unspilled_writes()
                .range((table, RowId::new(0))..)
                .take_while(|((wt, _), _)| *wt == table)
                .map(|((_, rid), op)| {
                    let key = match op {
                        WriteOp::Insert(r) | WriteOp::Update(r, _) | WriteOp::Patch(r, ..) => {
                            def.key_of(r)
                        }
                        WriteOp::Delete(..) | WriteOp::Cancelled => None,
                    };
                    (*rid, key)
                })
                .collect()
        };
        for (rid, key) in table_rows {
            self.remove_write_and_own_key(table, rid, key.as_ref())?;
            self.state
                .indexes
                .forget_with_undo(table, rid, !self.state.savepoints.is_empty());
        }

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
        for idx_id in live_indexes {
            s.overlay.catalog.add_lifecycle(LifecycleEntry {
                commit_ts: read_ts,
                version: next_ver,
                change: Lifecycle::DropIndex(idx_id),
            });
            s.ops.push(CatalogChange::DropIndex { index: idx_id });
        }
        for seq_name in owned_sequences {
            let key_lower = seq_name.to_ascii_lowercase();
            s.overlay
                .catalog
                .add_sequence(crate::catalog::SequenceEntry {
                    commit_ts: read_ts,
                    version: next_ver,
                    key: Arc::from(key_lower.as_str()),
                    def: None,
                    value_only: false,
                });
            if let Ok(mut guard) = s.staged_seq_overrides.lock()
                && let Some(prev) = guard.remove(&key_lower)
                && let Some(m) = mark.as_mut()
            {
                m.removed_seq_overrides.push((key_lower, prev));
            }
            s.ops.push(CatalogChange::DropSequence { name: seq_name });
        }
        s.overlay.catalog.add_lifecycle(LifecycleEntry {
            commit_ts: read_ts,
            version: next_ver,
            change: Lifecycle::DropTable(table),
        });
        s.ops.push(CatalogChange::DropTable { table });
        if let Some(m) = mark {
            self.state.undo.push(UndoEntry::Ddl(m));
        }
        Ok(())
    }
}
