//! Atomic staged-DDL + DML commit section and conflict validation.

use super::*;

impl<'e> Txn<'e> {
    /// Commits a transaction containing staged DDL (with or without buffered DML writes) inside a
    /// single drained `CommitSection` (`ADR-0060`).
    pub(in crate::txn) fn commit_with_ddl(
        mut self,
    ) -> (Result<Option<Timestamp>>, Option<CommitTrace>) {
        if let Err(e) = self.engine.close.check() {
            return (Err(e), None);
        }
        if let Err(e) = self.enter() {
            return (Err(e), None);
        }
        if self.state.overlay.is_spilled() {
            return (
                Err(Error::TransactionTooLarge {
                    size: usize::try_from(self.state.total_write_bytes).unwrap_or(usize::MAX),
                }),
                None,
            );
        }
        if let Err(e) = self.finish_staged_blobs() {
            return (Err(e), None);
        }
        let staged = self
            .state
            .staged_ddl
            .as_deref()
            .expect("commit_with_ddl requires staged_ddl");
        let engine = &*self.engine;

        // Admit existing written tables before acquiring the drained section.
        let existing_written_ids: BTreeSet<TableId> = self
            .state
            .overlay
            .unspilled_writes()
            .keys()
            .map(|(t, _)| *t)
            .filter(|t| t.get() < staged.base_table_count)
            .collect();
        for &t in &existing_written_ids {
            let table = self.catalog.table(t).clone();
            if let Err(e) = table
                .sink
                .admit_write()
                .and_then(|()| engine.admit_storage(&table))
            {
                return (Err(e), None);
            }
        }
        if let Err(e) = self.enter() {
            return (Err(e), None);
        }

        // Prepare DML payloads against the post-DDL staged catalog overlay before locking.
        let dml_prep = if self.state.overlay.mem_is_empty() {
            None
        } else {
            match self.prepare_dml_for_ddl_commit() {
                Ok(p) => Some(p),
                Err(e) => return (Err(e), None),
            }
        };

        let mut section = match crate::commit_fence::CommitFence::enter_ddl(engine) {
            Ok(s) => s,
            Err(e) => return (Err(e), None),
        };
        let trace = CommitTrace {
            assigned: Timestamp::new(engine.commit.assigned_ts.load(Ordering::Acquire)),
            visible: Timestamp::new(engine.commit.visible_ts.load(Ordering::Acquire)),
        };

        // Prune conflicts and verify transaction liveness inside the drained section.
        let (taken_len, freed_len) = dml_prep
            .as_ref()
            .map_or((0, 0), |p| (p.tuples.taken.len(), p.tuples.freed.len()));
        let recorded = crate::conflict::ConflictTable::entries_of(
            self.state.overlay.mem_len(),
            taken_len,
            freed_len,
            self.state.key_refs.len(),
        );
        let budget = crate::txn::commit::pressure_scaled_prune_budget(engine, recorded);
        let live_res = prune_then_check_liveness(
            &mut section.conflicts,
            &engine.snapshots.conflict_horizon,
            budget,
            || self.enter(),
        );
        engine
            .lsm_env
            .counters
            .set_conflict_bytes(section.conflicts.heap_bytes());
        if let Err(e) = live_res {
            return (Err(e), Some(trace));
        }

        // FCW 1: Reject if any concurrent structural DDL committed since `BEGIN` (SQLSTATE 40001).
        // Value-only non-transactional sequence advances (`nextval`/`setval`) do not invalidate
        // unrelated staged DDL.
        let latest_ver = section.catalog.catalog.latest_catalog_version();
        if latest_ver != staged.base_version
            && !section
                .catalog
                .catalog
                .only_sequence_advances_since(staged.base_version)
        {
            let conflict_table = staged
                .ops
                .iter()
                .find_map(|op| match op {
                    CatalogChange::CreateTable(d)
                    | CatalogChange::CreateTableWithIndexes { table: d, .. } => Some(d.id),
                    CatalogChange::CreateIndex(d) => Some(d.table),
                    CatalogChange::DropTable { table }
                    | CatalogChange::AlterTable { table, .. } => Some(*table),
                    _ => None,
                })
                .unwrap_or(TableId::new(0));
            return (
                Err(Error::WriteConflict {
                    table: conflict_table,
                    target: ConflictTarget::Row(RowId::new(0)),
                }),
                Some(trace),
            );
        }

        // FCW 2: Reject if any existing table receiving a staged `CREATE UNIQUE INDEX` was mutated
        // concurrently after `read_ts`.
        for &t in &staged.unique_index_tables {
            if section.catalog.last_mutation(t) > self.snapshot.read_ts
                || section
                    .conflicts
                    .table_bulk_loaded_after(t, self.snapshot.read_ts)
            {
                return (
                    Err(Error::WriteConflict {
                        table: t,
                        target: ConflictTarget::Row(RowId::new(0)),
                    }),
                    Some(trace),
                );
            }
        }

        // FCW 2b: a dropped table (`DROP TABLE`/`TRUNCATE`) or a table receiving a `NOT NULL`
        // column without a `DEFAULT` (validated empty at `read_ts`) must have had no commit after
        // `read_ts` (first committer wins, ADR-0017).
        for op in &staged.ops {
            let needs_unmutated = match op {
                CatalogChange::DropTable { table: t } => Some(*t),
                CatalogChange::AlterTable {
                    table: t,
                    change:
                        SchemaChange::AddColumn { column, default }
                        | SchemaChange::AddColumnBounded {
                            column, default, ..
                        },
                } if !column.nullable && *default == Value::Null => Some(*t),
                _ => None,
            };
            if let Some(t) = needs_unmutated
                && t.get() < staged.base_table_count
                && (section.catalog.last_mutation(t) > self.snapshot.read_ts
                    || section
                        .conflicts
                        .table_bulk_loaded_after(t, self.snapshot.read_ts))
            {
                return (
                    Err(Error::WriteConflict {
                        table: t,
                        target: ConflictTarget::Row(RowId::new(0)),
                    }),
                    Some(trace),
                );
            }
        }

        // FCW 3: Validate buffered DML writes, `staged_unique_building`, `index_complete`
        // (ADR-0030 decision 4), and `key_refs` against `section.conflicts`.
        if !section.staged_unique_building.is_empty() {
            for &(t, _) in self.state.overlay.unspilled_writes().keys() {
                if section.staged_unique_building.contains_key(&t) {
                    return (Err(Error::SchemaChanged { table: t }), Some(trace));
                }
            }
        }
        if let Some(prep) = &dml_prep {
            if let Err(e) =
                self.validate_dml_conflicts(&section.conflicts, &prep.keys, &prep.tuples)
            {
                return (Err(e), Some(trace));
            }
            for t in &prep.tuples.taken {
                let is_pk = section
                    .catalog
                    .catalog
                    .table_def(latest_ver, t.table)
                    .ok()
                    .and_then(|d| d.primary_key_index)
                    == Some(t.index);
                if !is_pk
                    && t.table.get() < staged.base_table_count
                    && t.index.get() < staged.base_index_count
                    && section.catalog.table(t.table).sink.index_complete(t.index)
                    && !self.state.indexes.probed_complete(t.table, t.row, t.index)
                {
                    return (Err(Error::SchemaChanged { table: t.table }), Some(trace));
                }
            }
        }

        // Fold any uncommitted `nextval`/`setval` advances on staged sequences into `commit_ops`.
        let mut commit_ops = staged.ops.clone();
        if let Ok(overrides) = staged.staged_seq_overrides.lock() {
            for (key, updated_def) in overrides.iter() {
                for op in commit_ops.iter_mut().rev() {
                    match op {
                        CatalogChange::CreateSequence(d) | CatalogChange::AlterSequence(d)
                            if d.name.eq_ignore_ascii_case(key) =>
                        {
                            *d = updated_def.clone();
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }

        // Build the atomic `CatalogRecord` (all staged ops at one `cat_ts` and `cat_version`).
        let cat_ts = section.durable.meta().visible_ts.next();
        let cat_version = latest_ver.next();
        let keep_batch = commit_ops.len() > 1
            || matches!(
                commit_ops.as_slice(),
                [CatalogChange::CreateIndex(def)] if def.is_ordered() && def.is_unique()
            );
        let change = if keep_batch {
            CatalogChange::Batch(commit_ops.clone())
        } else {
            commit_ops[0].clone()
        };
        let cat_rec = CatalogRecord {
            commit_ts: cat_ts,
            catalog_version: cat_version,
            change,
        };
        let cat_record = Record::Catalog(cat_rec.clone());

        let (commit_record, final_ts) = if let Some(prep) = dml_prep {
            let commit_ts = cat_ts.next();
            let commit_rec = CommitRecord {
                commit_ts,
                txn_id: self.txn_id,
                catalog_version: cat_version,
                mutations: prep.mutations,
            };
            // Single CRC32C WAL frame carrying BOTH `cat_rec` and `commit_rec` (`ADR-0060`).
            match crate::commit_fence::CommitFence::durable_commit_pair(
                engine,
                &mut section,
                &cat_rec,
                &commit_rec,
            ) {
                Ok(()) => {
                    if let Some(staged) = self.state.staged_blobs.as_mut() {
                        staged.mark_handed_off();
                        engine.blobs.record_committed(staged.entries_at(commit_ts));
                    }
                }
                Err(Error::CommitOutcomeUnknown) => {
                    if let Some(staged) = self.state.staged_blobs.as_mut() {
                        staged.mark_handed_off();
                    }
                    return (Err(Error::CommitOutcomeUnknown), Some(trace));
                }
                Err(e) => return (Err(e), Some(trace)),
            }
            (
                Some((
                    commit_rec,
                    prep.keys,
                    prep.prevs,
                    prep.images,
                    prep.deltas,
                    prep.tuples,
                    prep.bitmap_deltas,
                    prep.jbm_deltas,
                    prep.fts_deltas,
                )),
                commit_ts,
            )
        } else {
            if let Err(e) = crate::commit_fence::CommitFence::durable_commit(
                engine,
                &mut section,
                &cat_record,
                "transactional_ddl",
            ) {
                return (Err(e), Some(trace));
            }
            (None, cat_ts)
        };

        // From here on, the WAL frame is durable: any unwind must poison the engine.
        let _poison = engine.poison_on_unwind();
        section.push_history(&cat_record);

        let mut next_snap = (*section.catalog).clone();
        let mut created_lsm_tables: Vec<TableId> = Vec::new();
        let mut pending_bitmap_builds: Vec<(
            IndexDef,
            TableDef,
            Arc<crate::bitmap_segments::LiveBitmapIndex>,
        )> = Vec::new();
        let mut pending_empty_bitmaps: Vec<(
            IndexDef,
            Arc<crate::bitmap_segments::LiveBitmapIndex>,
        )> = Vec::new();
        let mut dropped_indexes: Vec<IndexDef> = Vec::new();
        let mut pending_ordered_builds: Vec<(IndexDef, TableDef)> = Vec::new();
        let mut pending_empty_fts: Vec<(IndexDef, Arc<crate::fts::LiveFts>)> = Vec::new();
        let mut pending_fts_builds: Vec<(
            IndexDef,
            TableDef,
            Vec<ColumnId>,
            Arc<crate::fts::LiveFts>,
        )> = Vec::new();
        let mut pending_empty_jbms: Vec<(IndexDef, Arc<crate::json_bitmap::LiveJsonBitmap>)> =
            Vec::new();
        let mut pending_jbm_builds: Vec<(
            IndexDef,
            TableDef,
            ColumnId,
            Arc<crate::json_bitmap::LiveJsonBitmap>,
        )> = Vec::new();
        let mut altered_existing_tables = false;

        // Collect all table definitions as they evolve across the batch ops.
        for op in cat_rec.change.ops() {
            match op {
                CatalogChange::CreateTable(def) => {
                    let next_seq = max_written_seq(self.state.overlay.unspilled_writes(), def.id);
                    let table = EngineInner::new_authority(
                        &engine.config,
                        &engine.locks,
                        &engine.lsm_env,
                        def,
                        cat_ts,
                        next_seq,
                        None,
                    )
                    .expect("validated table storage kind");
                    if let Some(storage) = table.storage() {
                        storage.start_storage();
                        created_lsm_tables.push(def.id);
                    }
                    next_snap.add_table(
                        CatalogEntry {
                            commit_ts: cat_ts,
                            version: cat_version,
                            def: std::sync::Arc::new(def.clone()),
                        },
                        table,
                    );
                }
                CatalogChange::CreateTableWithIndexes {
                    table: def,
                    indexes,
                } => {
                    let next_seq = max_written_seq(self.state.overlay.unspilled_writes(), def.id);
                    let table = EngineInner::new_authority(
                        &engine.config,
                        &engine.locks,
                        &engine.lsm_env,
                        def,
                        cat_ts,
                        next_seq,
                        None,
                    )
                    .expect("validated table storage kind");
                    if let Some(storage) = table.storage() {
                        storage.start_storage();
                        created_lsm_tables.push(def.id);
                    }
                    for idx_def in indexes {
                        if let Err(e) = table.sink.index_added(idx_def, def, cat_ts) {
                            engine.close.poison();
                            return (Err(e), Some(trace));
                        }
                        table.sink.index_backfilled(idx_def.id);
                        table.sink.set_index_complete(idx_def.id);
                    }
                    next_snap.add_table(
                        CatalogEntry {
                            commit_ts: cat_ts,
                            version: cat_version,
                            def: std::sync::Arc::new(def.clone()),
                        },
                        table,
                    );
                    for idx_def in indexes {
                        next_snap.catalog.add_index(IndexEntry {
                            commit_ts: cat_ts,
                            version: cat_version,
                            def: idx_def.clone(),
                        });
                        next_snap.catalog.add_lifecycle(LifecycleEntry {
                            commit_ts: cat_ts,
                            version: cat_version,
                            change: Lifecycle::IndexReady(idx_def.id),
                        });
                    }
                }
                CatalogChange::CreateIndex(idx_def) => {
                    let table_def = next_snap
                        .catalog
                        .table_def(cat_version, idx_def.table)
                        .expect("validated table exists")
                        .clone();
                    let table_handle = next_snap.table(idx_def.table).clone();
                    let is_created = staged.created_tables.contains(&idx_def.table);
                    match &idx_def.kind {
                        IndexKind::Ordered { .. } => {
                            if let Err(e) =
                                table_handle.sink.index_added(idx_def, &table_def, cat_ts)
                            {
                                engine.close.poison();
                                return (Err(e), Some(trace));
                            }
                            if is_created {
                                table_handle.sink.index_backfilled(idx_def.id);
                                table_handle.sink.set_index_complete(idx_def.id);
                            } else {
                                pending_ordered_builds.push((idx_def.clone(), table_def));
                            }
                        }
                        IndexKind::Bitmap { .. } => {
                            let positions =
                                rizzdb_index::segment::bitmap::PositionHeader::positions_of(
                                    idx_def, &table_def,
                                );
                            let has_table_writes = self.state.overlay.has_table(idx_def.table);
                            let live = engine.bitmap_segments.register_building(
                                idx_def.clone(),
                                positions,
                                final_ts,
                            );
                            if is_created && !has_table_writes {
                                pending_empty_bitmaps.push((idx_def.clone(), live));
                            } else {
                                pending_bitmap_builds.push((idx_def.clone(), table_def, live));
                            }
                        }
                        IndexKind::Fulltext { columns } => {
                            let has_table_writes = self.state.overlay.has_table(idx_def.table);
                            let live = engine.fts.register_building(
                                idx_def.clone(),
                                columns.clone(),
                                final_ts,
                            );
                            if is_created && !has_table_writes {
                                pending_empty_fts.push((idx_def.clone(), live));
                            } else {
                                pending_fts_builds.push((
                                    idx_def.clone(),
                                    table_def,
                                    columns.clone(),
                                    live,
                                ));
                            }
                        }
                        IndexKind::JsonBitmap { column } => {
                            let has_table_writes = self.state.overlay.has_table(idx_def.table);
                            let live = engine.json_bitmaps.register_building(
                                idx_def.clone(),
                                *column,
                                final_ts,
                            );
                            if is_created && !has_table_writes {
                                pending_empty_jbms.push((idx_def.clone(), live));
                            } else {
                                pending_jbm_builds.push((
                                    idx_def.clone(),
                                    table_def,
                                    *column,
                                    live,
                                ));
                            }
                        }
                    }
                    next_snap.catalog.add_index(IndexEntry {
                        commit_ts: cat_ts,
                        version: cat_version,
                        def: idx_def.clone(),
                    });
                }
                CatalogChange::IndexReady { index } => {
                    next_snap.catalog.add_lifecycle(LifecycleEntry {
                        commit_ts: cat_ts,
                        version: cat_version,
                        change: Lifecycle::IndexReady(*index),
                    });
                }
                CatalogChange::DropIndex { index } => {
                    let old_def = next_snap
                        .catalog
                        .index_def(cat_version, *index)
                        .expect("validated index exists")
                        .clone();
                    if old_def.is_ordered() {
                        next_snap
                            .table(old_def.table)
                            .sink
                            .index_dropped(old_def.id, cat_ts);
                    }
                    // Mark `st.dropped = true` inside `CommitSection` before any manifest `Remove`
                    // so concurrent flushes/builds cannot resurrect this dropped index (`ADR-0107`).
                    for store in engine.derived_stores() {
                        store.mark_dropped(old_def.id);
                    }
                    dropped_indexes.push(old_def);
                    // Cancel any earlier pending build created in this same batch if dropped later.
                    pending_ordered_builds.retain(|(d, _)| d.id != *index);
                    pending_fts_builds.retain(|(d, ..)| d.id != *index);
                    pending_empty_fts.retain(|(d, _)| d.id != *index);
                    pending_jbm_builds.retain(|(d, ..)| d.id != *index);
                    pending_empty_jbms.retain(|(d, _)| d.id != *index);
                    pending_bitmap_builds.retain(|(d, ..)| d.id != *index);
                    pending_empty_bitmaps.retain(|(d, _)| d.id != *index);
                    next_snap.catalog.add_lifecycle(LifecycleEntry {
                        commit_ts: cat_ts,
                        version: cat_version,
                        change: Lifecycle::DropIndex(*index),
                    });
                }
                CatalogChange::DropTable { table } => {
                    created_lsm_tables.retain(|t| *t != *table);
                    for idx_entry in &next_snap.catalog.indexes {
                        if idx_entry.def.table == *table {
                            for store in engine.derived_stores() {
                                store.mark_dropped(idx_entry.def.id);
                            }
                        }
                    }
                    next_snap.catalog.add_lifecycle(LifecycleEntry {
                        commit_ts: cat_ts,
                        version: cat_version,
                        change: Lifecycle::DropTable(*table),
                    });
                }
                CatalogChange::AlterTable { table, change } => {
                    let current = next_snap
                        .catalog
                        .table_def(cat_version, *table)
                        .expect("validated table exists")
                        .clone();
                    let evolved = current
                        .evolve(change, cat_ts, cat_version.get())
                        .expect("validated schema change");
                    next_snap
                        .table(*table)
                        .sink
                        .schema_changed(&evolved, cat_ts);
                    if table.get() < staged.base_table_count {
                        altered_existing_tables = true;
                    }
                    next_snap.catalog.add_table(CatalogEntry {
                        commit_ts: cat_ts,
                        version: cat_version,
                        def: std::sync::Arc::new(evolved),
                    });
                }
                CatalogChange::CreateView(def) => {
                    next_snap.catalog.add_view(crate::catalog::ViewEntry {
                        commit_ts: cat_ts,
                        version: cat_version,
                        key: std::sync::Arc::from(def.name.to_ascii_lowercase()),
                        def: Some(std::sync::Arc::new(def.clone())),
                    });
                }
                CatalogChange::DropView { name } => {
                    next_snap.catalog.add_view(crate::catalog::ViewEntry {
                        commit_ts: cat_ts,
                        version: cat_version,
                        key: std::sync::Arc::from(name.to_ascii_lowercase()),
                        def: None,
                    });
                }
                CatalogChange::CreateSchema { name } => {
                    next_snap.catalog.add_schema(crate::catalog::SchemaEntry {
                        commit_ts: cat_ts,
                        version: cat_version,
                        key: std::sync::Arc::from(name.to_ascii_lowercase()),
                        live: true,
                    });
                }
                CatalogChange::DropSchema { name } => {
                    next_snap.catalog.add_schema(crate::catalog::SchemaEntry {
                        commit_ts: cat_ts,
                        version: cat_version,
                        key: std::sync::Arc::from(name.to_ascii_lowercase()),
                        live: false,
                    });
                }
                CatalogChange::CreateSequence(def) | CatalogChange::AlterSequence(def) => {
                    next_snap
                        .catalog
                        .add_sequence(crate::catalog::SequenceEntry {
                            commit_ts: cat_ts,
                            version: cat_version,
                            key: std::sync::Arc::from(def.name.to_ascii_lowercase()),
                            def: Some(std::sync::Arc::new(def.clone())),
                            value_only: false,
                        });
                }
                CatalogChange::DropSequence { name } => {
                    next_snap
                        .catalog
                        .add_sequence(crate::catalog::SequenceEntry {
                            commit_ts: cat_ts,
                            version: cat_version,
                            key: std::sync::Arc::from(name.to_ascii_lowercase()),
                            def: None,
                            value_only: false,
                        });
                }
                _ => {}
            }
        }

        // Record auto-drop build failures BEFORE `swap_for_ddl` so no concurrent
        // `wait_index_ready` can observe `index_dropped == true` before `drop_index_failure` is
        // visible in `engine.builds` (`ADR-0030` decision 5).
        let retired_build_jobs = engine.builds.apply_ddl_drops(
            dropped_indexes.iter().map(|idx| idx.id),
            staged.drop_index_failure.as_ref(),
            final_ts,
        );
        // Swap the catalog snapshot, retire dropped reps, register new bitmap reps, apply mixed
        // DML mutations if present, and publish `visible_ts` atomically to `final_ts` in ONE
        // `Release` store so no reader ever observes DDL without its paired DML.
        let previous = crate::catalog::swap_for_ddl(
            &engine.locks,
            &engine.catalog,
            &mut section.catalog,
            next_snap,
        );
        section.publish(&cat_record, &[]);

        let mut mutated_lsm_tables: Vec<crate::table::LsmStorage> = Vec::new();
        let mut bitmap_needs_maint = false;
        let mut retired_bitmap_snaps = Vec::new();
        let mut retired_jbm_snaps = Vec::new();
        let mut retired_fts_snaps = Vec::new();
        let had_dml = commit_record.is_some();
        if let Some((
            commit_rec,
            _keys,
            prevs,
            images,
            deltas,
            tuples,
            bitmap_deltas,
            jbm_deltas,
            fts_deltas,
        )) = commit_record
        {
            let commit_ts = commit_rec.commit_ts;
            let written_ids: Vec<TableId> = {
                let mut ids: Vec<TableId> = commit_rec.mutations.iter().map(|m| m.table).collect();
                ids.dedup();
                ids
            };
            let real_tables: Vec<Arc<Table>> = written_ids
                .iter()
                .map(|t| section.catalog.table(*t).clone())
                .collect();
            crate::catalog::apply_commit(&real_tables, &commit_rec, &prevs, &images, &deltas);
            let (r, m) = engine
                .bitmap_segments
                .apply_prepared(commit_ts, bitmap_deltas);
            retired_bitmap_snaps = r;
            bitmap_needs_maint |= m;
            let (rj, mj) = engine.json_bitmaps.apply_prepared(commit_ts, jbm_deltas);
            retired_jbm_snaps = rj;
            bitmap_needs_maint |= mj;
            let (rf, mf) = engine.fts.apply_prepared(commit_ts, fts_deltas);
            retired_fts_snaps = rf;
            bitmap_needs_maint |= mf;
            section.conflicts.record_with_refs(
                commit_ts,
                self.state.overlay.unspilled_writes().keys().copied(),
                tuples
                    .taken
                    .into_iter()
                    .map(|t| (t.table, t.index, t.prefix)),
                tuples.freed,
                self.state.key_refs.iter().cloned(),
            );
            if !self.state.key_ref_overflow.is_empty() {
                let mut overflow = crate::conflict::ChunkedCommitConflict::new(commit_ts);
                for &(t, idx) in &self.state.key_ref_overflow {
                    overflow.ref_indexes.insert((t, idx));
                }
                overflow.finalize_bytes();
                section.conflicts.record_chunked(overflow);
            }
            engine
                .lsm_env
                .counters
                .set_conflict_bytes(section.conflicts.heap_bytes());
            let commit_wal = Record::Commit(commit_rec);
            section.publish(&commit_wal, &images);
            if engine.tasks.executor.is_some() {
                for t in &real_tables {
                    if let Some(s) = t.storage() {
                        mutated_lsm_tables.push(s.clone());
                    }
                }
            }
        }

        engine
            .commit
            .visible_ts
            .store(final_ts.get(), Ordering::Release);

        // Pin `final_ts` while still holding `CommitSection` if any FTS/JsonBitmap/Bitmap backfill runs.
        let build_pin = (!pending_fts_builds.is_empty()
            || !pending_jbm_builds.is_empty()
            || !pending_bitmap_builds.is_empty())
        .then(|| {
            crate::registry::SnapshotRegistry::pin_current(
                &engine.snapshots.registry,
                &engine.commit.visible_ts,
                crate::registry::PinKind::Maintenance(crate::registry::MaintenancePurpose::Build),
                &*engine.config.clock,
            )
        });

        // Unfence any unique indexes or tables dropped in this batch, and unconditionally fence
        // every staged `CREATE UNIQUE INDEX` on an existing table inside `CommitSection` until it
        // reaches `IndexReady` or is dropped/failed — even when `workers == 0` or if the process
        // crashes and reopens before backfill completes (`ADR-0060`).
        for old_idx in &dropped_indexes {
            if old_idx.is_unique() {
                section.unfence_unique_build(old_idx.table, old_idx.id);
            }
        }
        let mut had_dropped_tables = false;
        for op in &staged.ops {
            if let CatalogChange::DropTable { table } = op {
                section.unfence_table_unique_builds(*table);
                had_dropped_tables = true;
            }
        }
        for (idx, _) in &pending_ordered_builds {
            if idx.is_unique() {
                section.fence_unique_build(idx.table, idx.id);
            }
        }
        let can_help_ordered = !engine.tasks.background.load(Ordering::Acquire)
            || engine
                .tasks
                .executor
                .as_deref()
                .is_some_and(|e| e.concurrent_workers() > 0);
        drop(section);
        drop(previous);
        drop(retired_bitmap_snaps);
        drop(retired_jbm_snaps);
        drop(retired_fts_snaps);
        // Release this transaction's own snapshot pin before reaping dropped tables so
        // `reap_dropped_tables()` sees the updated version horizon immediately (mirroring
        // `Txn::commit_traced`). FTS/JBM/Bitmap backfills hold `build_pin` at `final_ts`, and
        // ordered builds hold their own maintenance pins.
        self.release_row_locks();
        drop(self.pin);

        #[cfg(feature = "testing")]
        if !dropped_indexes.is_empty() {
            let hook = engine
                .hooks
                .drop_index_hook
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(hook) = hook {
                hook();
            }
        }

        // Clean up dropped index tasks, builds, reps, sidecars, and dropped tables outside section.
        for job in retired_build_jobs {
            engine.retire_build_job(job);
        }
        for old_idx in &dropped_indexes {
            for store in engine.derived_stores() {
                store.remove_index(old_idx.id, Some(engine.vfs.as_ref()));
            }
            engine.remove_rep(RepId::Index(old_idx.id));
            engine.end_dropped_build(old_idx.id);
        }
        if !dropped_indexes.is_empty() || had_dropped_tables {
            engine.lsm_env.progress.bump();
        }
        if had_dropped_tables {
            engine.reap_dropped_tables();
        }
        if !dropped_indexes.is_empty() || had_dropped_tables || had_dml {
            engine.reconcile_memory_budget();
        }
        for tid in created_lsm_tables {
            engine.spawn_storage_task(tid);
        }
        if altered_existing_tables {
            engine.wake_storage_news();
        }
        if !mutated_lsm_tables.is_empty() {
            engine.wake_after_commit(&mutated_lsm_tables);
        }
        if bitmap_needs_maint {
            engine.wake_bitmap_indexes();
        }

        // Register ALL pending ordered builds before waiting on any of them so no build is
        // orphaned even if an earlier FTS/JsonBitmap/Bitmap/ordered step hits a transient error.
        for (idx_def, table_def) in &pending_ordered_builds {
            engine.register_build(idx_def, table_def, cat_ts);
        }

        for (_idx_def, live) in pending_empty_bitmaps {
            engine.finish_empty_seg_build(&engine.bitmap_segments, final_ts, &live);
        }
        // Complete ALL Bitmap / FTS / JsonBitmap builds synchronously while `build_pin` holds `final_ts`.
        for (_idx_def, table_def, live) in pending_bitmap_builds {
            let _ = engine.finish_staged_seg_build(
                &engine.bitmap_segments,
                &table_def,
                final_ts,
                &live,
            );
        }
        for (_idx_def, live) in pending_empty_jbms {
            engine.finish_empty_seg_build(&engine.json_bitmaps, final_ts, &live);
        }
        for (_idx_def, live) in pending_empty_fts {
            engine.finish_empty_seg_build(&engine.fts, final_ts, &live);
        }
        for (_idx_def, table_def, _columns, live) in pending_fts_builds {
            let _ = engine.finish_staged_seg_build(&engine.fts, &table_def, final_ts, &live);
        }
        for (_idx_def, table_def, _column, live) in pending_jbm_builds {
            let _ =
                engine.finish_staged_seg_build(&engine.json_bitmaps, &table_def, final_ts, &live);
        }
        drop(build_pin);

        // Wait synchronously for ordered builds when this thread or a worker pool can advance
        // them (avoiding deadlock under single-threaded deterministic test executors). Because
        // the transaction has already durably committed and published `final_ts`, never turn a
        // post-commit wait error (e.g. concurrent `Engine::close()`) into a definite commit error.
        if can_help_ordered {
            for (idx_def, _) in &pending_ordered_builds {
                loop {
                    match engine.wait_index_ready(idx_def.id, Duration::from_millis(50)) {
                        Ok(_) => break,
                        Err(Error::NotCovered { .. }) => continue,
                        Err(_) => break,
                    }
                }
            }
        }

        // `self.pin` drops here, after all index builds have completed.
        (Ok(Some(final_ts)), Some(trace))
    }

    pub(super) fn prepare_dml_for_ddl_commit(&self) -> Result<PreparedDdlDml> {
        let store = self.catalog_view();
        let ver = self.effective_catalog_version();
        let writes = self.state.overlay.unspilled_writes();
        let keys: Vec<Option<Key>> = writes
            .iter()
            .map(|((t, _), op)| match op {
                WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) => {
                    let def = store.catalog.table_def(ver, *t).expect("validated table");
                    def.key_of(row)
                }
                WriteOp::Delete(key, _) => key.clone(),
                WriteOp::Cancelled => None,
            })
            .collect();
        let mutations: Vec<RowMutation> = writes
            .iter()
            .map(|((t, id), op)| RowMutation {
                table: *t,
                row_id: *id,
                op: match op {
                    WriteOp::Insert(row) | WriteOp::Update(row, _) => MutationOp::Put(row.clone()),
                    WriteOp::Patch(row, changed, _, base_ts) => MutationOp::Patch {
                        base_ts: *base_ts,
                        slots: changed
                            .iter()
                            .map(|c| (*c, row.get(*c).cloned().unwrap_or(Value::Null)))
                            .collect(),
                    },
                    WriteOp::Delete(..) => MutationOp::Delete,
                    WriteOp::Cancelled => {
                        unreachable!("Cancelled writes do not occur with staged DDL")
                    }
                },
            })
            .collect();
        let prevs = writes
            .values()
            .zip(&keys)
            .map(|(op, key)| {
                op.prev_len().map(|len| OwnedPrev {
                    len,
                    key: key.clone(),
                    ts: Timestamp::ZERO,
                    row: None,
                })
            })
            .collect();
        let images = writes
            .values()
            .map(|op| match op {
                WriteOp::Patch(row, ..) => Some(row.clone()),
                _ => None,
            })
            .collect();
        let mut tuples = rizzdb_index::ordered::WriteIndexes::default();
        let mut ordered: BTreeMap<TableId, Vec<OrderedIx>> = BTreeMap::new();
        let mut deltas = Vec::with_capacity(writes.len());
        let skip_tombstones = self.engine.config.test_skip_index_tombstones();
        for ((t, id), op) in writes {
            let def = store.catalog.table_def(ver, *t)?;
            if !ordered.contains_key(t) {
                ordered.insert(
                    *t,
                    crate::ordered::secondary_ordered_of_table(&store.catalog, ver, def),
                );
            }
            let ixs = &ordered[t];
            deltas.push(crate::txn::commit::row_ordered_index_deltas(
                *t,
                *id,
                op,
                def,
                ixs,
                &self.state.indexes,
                Some(self.engine.blob_reader.as_ref()),
                Some(&mut tuples),
                skip_tombstones,
            )?);
        }
        let resolved_derived = crate::blobs::resolve_write_ops_for_cols(
            writes,
            |tid| {
                let mut cols = Vec::new();
                for live in self.engine.bitmap_segments.indexes_of_table(tid) {
                    cols.extend(live.def.bitmap_positions().iter().map(|p| p.column));
                }
                for ix in self.engine.json_bitmaps.indexes_of(tid) {
                    cols.push(ix.spec);
                }
                for ix in self.engine.fts.indexes_of(tid) {
                    cols.extend(ix.spec.iter().copied());
                }
                cols.sort();
                cols.dedup();
                cols
            },
            self.engine.blob_reader.as_ref(),
        )?;
        let derived_writes = resolved_derived.as_ref().unwrap_or(writes);
        let bitmap_deltas = self.engine.bitmap_segments.prepare_for_writes(
            derived_writes,
            self.snapshot.read_ts,
            |tid| {
                // Only existing tables have live bitmap indexes; newly created tables' indexes
                // are built from the authority at `final_ts`.
                self.table_def_unguarded(tid)
            },
            |tid| Ok(self.reader_of(tid)),
        )?;
        let jbm_deltas = self.engine.json_bitmaps.prepare_for_writes(
            derived_writes,
            self.snapshot.read_ts,
            |tid| self.table_def_unguarded(tid),
            |tid| Ok(self.reader_of(tid)),
        )?;
        let fts_deltas = self.engine.fts.prepare_for_writes(
            derived_writes,
            self.snapshot.read_ts,
            |tid| self.table_def_unguarded(tid),
            |tid| Ok(self.reader_of(tid)),
        )?;
        Ok(PreparedDdlDml {
            keys,
            mutations,
            prevs,
            images,
            deltas,
            tuples,
            bitmap_deltas,
            jbm_deltas,
            fts_deltas,
        })
    }

    pub(super) fn validate_dml_conflicts(
        &self,
        conflicts: &crate::conflict::ConflictTable,
        keys: &[Option<Key>],
        tuples: &rizzdb_index::ordered::WriteIndexes,
    ) -> Result<()> {
        if let Some((table, target)) = self.find_conflict(conflicts, keys, self.snapshot.read_ts) {
            return Err(Error::WriteConflict { table, target });
        }
        let is_pk = |table: TableId, index: IndexId| -> bool {
            self.def_of(table).ok().and_then(|d| d.primary_key_index) == Some(index)
        };
        if let Some(t) = tuples.taken.iter().find(|t| {
            !is_pk(t.table, t.index)
                && conflicts.index_changed_after(t.table, t.index, &t.prefix, self.snapshot.read_ts)
        }) {
            return Err(Error::WriteConflict {
                table: t.table,
                target: ConflictTarget::IndexKey {
                    index: t.index,
                    key: t.prefix.clone(),
                },
            });
        }
        for (table, index, key) in &self.state.key_refs {
            if conflicts.index_freed_after(*table, *index, key, self.snapshot.read_ts) {
                let target = if is_pk(*table, *index) {
                    ConflictTarget::Key(key.clone())
                } else {
                    ConflictTarget::IndexKey {
                        index: *index,
                        key: key.clone(),
                    }
                };
                return Err(Error::WriteConflict {
                    table: *table,
                    target,
                });
            }
        }
        for &(table, index) in &self.state.key_ref_overflow {
            if conflicts.any_index_freed_after(table, index, self.snapshot.read_ts) {
                return Err(Error::WriteConflict {
                    table,
                    target: ConflictTarget::Row(RowId::new(0)),
                });
            }
        }
        for (t, index, key) in &tuples.freed {
            if conflicts.index_referenced_after(*t, *index, key, self.snapshot.read_ts) {
                let target = if is_pk(*t, *index) {
                    ConflictTarget::Key(key.clone())
                } else {
                    ConflictTarget::IndexKey {
                        index: *index,
                        key: key.clone(),
                    }
                };
                return Err(Error::WriteConflict { table: *t, target });
            }
        }
        Ok(())
    }
}

// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
pub(super) struct PreparedDdlDml {
    keys: Vec<Option<Key>>,
    mutations: Vec<RowMutation>,
    prevs: Vec<Option<OwnedPrev>>,
    images: Vec<Option<Row>>,
    deltas: Vec<Vec<crate::authority::IndexDelta>>,
    tuples: rizzdb_index::ordered::WriteIndexes,
    bitmap_deltas: crate::bitmap_segments::PreparedBitmapCommit,
    jbm_deltas: crate::json_bitmap::PreparedJsonCommit,
    fts_deltas: crate::fts::PreparedFtsCommit,
}

pub(super) fn max_written_seq(writes: &BTreeMap<(TableId, RowId), WriteOp>, table: TableId) -> u64 {
    writes
        .range((table, RowId::new(0))..)
        .take_while(|((wt, _), _)| *wt == table)
        .last()
        .map_or(0, |((_, id), _)| id.sequence.saturating_add(1))
}

/// Returns `true` when a column `DEFAULT` SQL expression invokes `nextval(...)` naming
/// `canonical_seq_name` (either directly or as an unqualified bare name in `public`).
pub(super) fn default_expr_references_sequence(expr: &str, canonical_seq_name: &str) -> bool {
    let lower = expr.to_ascii_lowercase();
    let (seq_sch, seq_bare) = rizzdb_core::split_schema_name(canonical_seq_name);
    let mut rest = lower.as_str();
    let mut offset = 0usize;
    while let Some(pos) = rest.find("nextval") {
        let after_kw = offset + pos + "nextval".len();
        let tail = expr[after_kw..].trim_start();
        if let Some(after_paren) = tail.strip_prefix('(') {
            let arg = after_paren.trim_start();
            if let Some(after_quote) = arg.strip_prefix('\'') {
                let mut lit = String::new();
                let mut chars = after_quote.chars().peekable();
                while let Some(c) = chars.next() {
                    if c == '\'' {
                        if chars.peek() == Some(&'\'') {
                            chars.next();
                            lit.push('\'');
                        } else {
                            break;
                        }
                    } else {
                        lit.push(c);
                    }
                }
                let (lit_sch, lit_bare) = rizzdb_core::parse_qualified_ident(&lit);
                let lit_canon = match lit_sch {
                    Some(s) => rizzdb_core::make_schema_key(&s, &lit_bare),
                    None => lit_bare,
                };
                if lit_canon.eq_ignore_ascii_case(canonical_seq_name)
                    || (seq_sch.eq_ignore_ascii_case("public")
                        && lit_canon.eq_ignore_ascii_case(seq_bare))
                {
                    return true;
                }
            }
        }
        offset = after_kw;
        rest = &lower[offset..];
    }
    false
}
