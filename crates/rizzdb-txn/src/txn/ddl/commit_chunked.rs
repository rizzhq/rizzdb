//! Chunked atomic staged-DDL + DML commit path (`KIND_CATALOG_AND_COMMIT` v2, `ADR-0060`,
//! `ADR-0081`) for transactions whose write set spilled or exceeds half of `MAX_RECORD` —
//! including large-table streaming `ALTER TABLE` rewrites.

use super::*;
use crate::catalog::CommittedTableId;
use rizzdb_log::RowMutation;

impl<'e> Txn<'e> {
    /// Commits a staged-DDL transaction whose write set is spilled or large via chunked WAL
    /// frames (`KIND_TXN_CHUNK` streamed outside the commit lock + one atomic
    /// `KIND_CATALOG_AND_COMMIT` v2 frame inside drained `CommitFence::enter_ddl`), followed by
    /// bounded-memory streaming authority apply (`publish_chunked_ddl_unlocked`) before advancing
    /// `visible_ts` atomically from `cat_ts - 1` to `commit_ts`.
    ///
    /// Caller has already checked `close.check()`, `enter()`, `finish_staged_blobs()`, and
    /// `remap_staged_ids_to_committed()`.
    pub(super) fn commit_with_ddl_chunked(
        mut self,
    ) -> (Result<Option<Timestamp>>, Option<CommitTrace>) {
        const CHUNK_TARGET_BYTES: usize = 3 * 1024 * 1024;

        let engine = &*self.engine;
        let staged = self
            .state
            .staged_ddl
            .as_deref()
            .expect("commit_with_ddl_chunked requires staged_ddl");

        let mut touched_ids = self.state.overlay.touched_tables();
        // Build post-DDL TableDefs and secondary OrderedIx lists from the remapped staged overlay.
        // A table that was written (spilled) and then dropped or truncated in this transaction
        // still appears in `touched_ids` via `WriteOp::Cancelled` tombstones, so skip dropped
        // tables here and verify in `feed_entry` that no non-Cancelled mutation targets a missing
        // table. Secondary indexes MUST exclude `def.primary_key_index` (handled separately by
        // `pk_index_delta` in `row_ordered_index_deltas`).
        let mut defs: BTreeMap<TableId, TableDef> = BTreeMap::new();
        let mut ordered_ixs: BTreeMap<TableId, Vec<OrderedIx>> = BTreeMap::new();
        for &t in &touched_ids {
            let def = match staged.overlay.catalog.table_def(staged.version, t) {
                Ok(d) => d.clone(),
                Err(Error::UnknownTable { .. }) => continue,
                Err(e) => return (Err(e), None),
            };
            let ixs = crate::ordered::secondary_ordered_of_table(
                &staged.overlay.catalog,
                staged.version,
                &def,
            );
            defs.insert(t, def);
            ordered_ixs.insert(t, ixs);
        }
        for &t in defs.keys() {
            if staged.created_tables.contains(&t) {
                continue;
            }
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

        // Pin WAL segments before appending chunk 0 so checkpoint cleanup / backups cannot drop
        // chunk 0 before `KIND_CATALOG_AND_COMMIT` v2 is written (`ADR-0081`).
        let wal_hold = {
            let _bulk_read = engine.commit.bulk_gate.read();
            let wal_pin_ts = engine
                .commit
                .wal_segments
                .current_segment_first_ts()
                .map(|ts| Timestamp::new(ts.get().saturating_sub(1)))
                .unwrap_or_else(|| {
                    Timestamp::new(engine.commit.assigned_ts.load(Ordering::Acquire))
                });
            engine.commit.wal_holds.hold_wal(wal_pin_ts)
        };

        let mut conflict_summary = crate::conflict::ChunkedCommitConflict::new(Timestamp::ZERO);
        let mut max_seqs: BTreeMap<TableId, u64> = BTreeMap::new();
        let mut chunk_mutations: Vec<RowMutation> = Vec::new();
        let mut chunk_bytes: usize = 32;
        let mut chunk_index: u32 = 0;
        let mut chunks_crc: u32 = 0;

        let append_wal_abort = || {
            if matches!(
                engine.commit.wal_appender.append_abort(self.txn_id),
                Err(Error::CommitOutcomeUnknown | Error::Poisoned)
            ) {
                engine.poison();
            }
        };

        let flush_chunk = |chunk_mutations: &mut Vec<RowMutation>,
                           chunk_bytes: &mut usize,
                           chunk_index: &mut u32,
                           chunks_crc: &mut u32|
         -> Result<()> {
            if chunk_mutations.is_empty() {
                return Ok(());
            }
            let chunk = rizzdb_log::TxnChunkRecord {
                txn_id: self.txn_id,
                chunk_no: *chunk_index,
                mutations: std::mem::take(chunk_mutations),
            };
            let (crc, _seg_ts) = match engine.commit.wal_appender.append_chunk(&chunk) {
                Ok(v) => v,
                Err(e @ (Error::CommitOutcomeUnknown | Error::Poisoned)) => {
                    engine.poison();
                    return Err(e);
                }
                Err(e) => return Err(e),
            };
            *chunks_crc = rizzdb_log::codec::accumulate_chunks_crc(*chunks_crc, crc);
            *chunk_index = chunk_index
                .checked_add(1)
                .ok_or(Error::TransactionTooLarge { size: usize::MAX })?;
            *chunk_bytes = 32;
            Ok(())
        };

        let created_tables = &staged.created_tables;
        let mut append_err: Option<Error> = None;
        let mut feed_entry = |t: TableId, id: RowId, op: WriteOp| -> bool {
            if matches!(op, WriteOp::Cancelled) {
                return true;
            }
            debug_assert!(
                !t.is_staged(),
                "engine bug: staged TableId escaped into chunked DDL commit"
            );
            let Some(def) = defs.get(&t) else {
                append_err = Some(Error::UnknownTable { table: t });
                return false;
            };
            let ixs = ordered_ixs.get(&t).map_or(&[][..], Vec::as_slice);
            if let Err(e) = super::super::commit_chunked::check_write_encoded_key_lens(
                t,
                id,
                &op,
                def,
                ixs,
                &self.state.indexes,
                engine.blob_reader.as_ref(),
            ) {
                append_err = Some(e);
                return false;
            }
            let est = super::super::write::estimate_write_op_bytes(&op);
            if !chunk_mutations.is_empty()
                && chunk_bytes.saturating_add(est) > CHUNK_TARGET_BYTES
                && let Err(e) = flush_chunk(
                    &mut chunk_mutations,
                    &mut chunk_bytes,
                    &mut chunk_index,
                    &mut chunks_crc,
                )
            {
                append_err = Some(e);
                return false;
            }
            // Newly created tables (`created_tables`) did not exist before `cat_ts` and cannot
            // conflict with any concurrent transaction whose `read_ts < commit_ts`; skipping them
            // keeps `ConflictTable` O(1) RAM on large table-rewrite `ALTER TABLE` migrations.
            if !created_tables.contains(&t) {
                let ct = CommittedTableId::assert_committed(t);
                conflict_summary.note_row(ct, id);
                if def.has_primary_key() || ixs.iter().any(|ix| ix.unique) {
                    conflict_summary.note_key_table(ct);
                }
            }
            let next_seq = id.sequence.saturating_add(1);
            max_seqs
                .entry(t)
                .and_modify(|s| *s = (*s).max(next_seq))
                .or_insert(next_seq);
            let (m, _, _, _) = super::super::commit::build_chunk_mutation(
                t,
                id,
                op,
                def,
                &[],
                &self.state.indexes,
                None,
                false,
            )
            .expect("build_deltas=false never reads blobs");
            chunk_mutations.push(m);
            chunk_bytes = chunk_bytes.saturating_add(est);
            true
        };

        match self.state.overlay.merged_all_iter() {
            Ok(Some(mut iter)) => loop {
                match iter.next_entry() {
                    Ok(Some((t, id, op))) => {
                        if !feed_entry(t, id, op) {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        append_err = Some(e);
                        break;
                    }
                }
            },
            Ok(None) => {
                for (&(t, id), op) in self.state.overlay.unspilled_writes() {
                    if !feed_entry(t, id, op.clone()) {
                        break;
                    }
                }
            }
            Err(e) => append_err = Some(e),
        }
        if append_err.is_none()
            && let Err(e) = flush_chunk(
                &mut chunk_mutations,
                &mut chunk_bytes,
                &mut chunk_index,
                &mut chunks_crc,
            )
        {
            append_err = Some(e);
        }

        if let Some(e) = append_err {
            if chunk_index > 0 {
                append_wal_abort();
            }
            drop(wal_hold);
            return (Err(e), None);
        }

        // Retain only tables with at least one non-Cancelled mutation.
        touched_ids.retain(|t| max_seqs.contains_key(t));
        defs.retain(|t, _| max_seqs.contains_key(t));
        ordered_ixs.retain(|t, _| max_seqs.contains_key(t));

        let had_dml = chunk_index > 0;
        let wal_hold = if had_dml {
            Some(wal_hold)
        } else {
            drop(wal_hold);
            None
        };

        for (t, idx, k) in &self.state.key_refs {
            if !created_tables.contains(t) {
                conflict_summary.note_key_ref(
                    CommittedTableId::assert_committed(*t),
                    *idx,
                    k.clone(),
                );
            }
        }
        for &(t, idx) in &self.state.key_ref_overflow {
            if !created_tables.contains(&t) {
                conflict_summary
                    .ref_indexes
                    .insert((CommittedTableId::assert_committed(t), idx));
            }
        }
        conflict_summary.finalize_bytes();
        let unprobed_unique = self.state.indexes.unprobed_unique_indexes();

        let mut section = match crate::commit_fence::CommitFence::enter_ddl(engine) {
            Ok(s) => s,
            Err(e) => {
                if had_dml {
                    append_wal_abort();
                }
                drop(wal_hold);
                return (Err(e), None);
            }
        };
        let trace = CommitTrace {
            assigned: Timestamp::new(engine.commit.assigned_ts.load(Ordering::Acquire)),
            visible: Timestamp::new(engine.commit.visible_ts.load(Ordering::Acquire)),
        };

        let abort_and_return = |section: crate::CommitGuard<'_>,
                                wal_hold: Option<rizzdb_log::checkpoint::WalHold>,
                                err: Error|
         -> (Result<Option<Timestamp>>, Option<CommitTrace>) {
            drop(section);
            if had_dml {
                append_wal_abort();
            }
            drop(wal_hold);
            (Err(err), Some(trace))
        };

        let budget = crate::txn::commit_validator::pressure_scaled_prune_budget(
            engine,
            self.state.key_refs.len(),
        );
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
            return abort_and_return(section, wal_hold, e);
        }

        // FCW 1: Reject if any concurrent structural DDL committed since `BEGIN`.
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
            return abort_and_return(
                section,
                wal_hold,
                Error::WriteConflict {
                    table: conflict_table,
                    target: ConflictTarget::Row(RowId::new(0)),
                },
            );
        }

        // FCW 2: Validate all staged DDL operations against concurrent DML / bulk loads / FK refs.
        let dml_fence_tables =
            match crate::txn::commit_validator::CommitValidator::validate_staged_ddl(
                staged,
                &section,
                latest_ver,
                self.snapshot.read_ts,
            ) {
                Ok(tables) => tables,
                Err(e) => return abort_and_return(section, wal_hold, e),
            };

        // FCW 3: Validate chunked DML writes, `staged_unique_building`, `index_complete`, and
        // `key_refs` against `section.conflicts`.
        if !section.staged_unique_building.is_empty() {
            for &t in &touched_ids {
                if !staged.created_tables.contains(&t)
                    && section.staged_unique_building.contains_key(&t)
                {
                    return abort_and_return(section, wal_hold, Error::SchemaChanged { table: t });
                }
            }
        }
        if had_dml
            && let Some((table, target)) = section
                .conflicts
                .find_chunked_conflict(&conflict_summary, self.snapshot.read_ts)
        {
            return abort_and_return(section, wal_hold, Error::WriteConflict { table, target });
        }
        for (table, index, key) in &self.state.key_refs {
            if staged.created_tables.contains(table) {
                continue;
            }
            if section.conflicts.index_freed_after(
                CommittedTableId::assert_committed(*table),
                *index,
                key,
                self.snapshot.read_ts,
            ) {
                let target = if section
                    .catalog
                    .catalog
                    .table_def(latest_ver, *table)
                    .ok()
                    .and_then(|d| d.primary_key_index)
                    == Some(*index)
                {
                    ConflictTarget::Key(key.clone())
                } else {
                    ConflictTarget::IndexKey {
                        index: *index,
                        key: Box::new(key.clone()),
                    }
                };
                return abort_and_return(
                    section,
                    wal_hold,
                    Error::WriteConflict {
                        table: *table,
                        target,
                    },
                );
            }
        }
        for &(table, index) in &self.state.key_ref_overflow {
            if staged.created_tables.contains(&table) {
                continue;
            }
            if section.conflicts.any_index_freed_after(
                CommittedTableId::assert_committed(table),
                index,
                self.snapshot.read_ts,
            ) {
                return abort_and_return(
                    section,
                    wal_hold,
                    Error::WriteConflict {
                        table,
                        target: ConflictTarget::Row(RowId::new(0)),
                    },
                );
            }
        }
        for &(t, idx) in &unprobed_unique {
            if staged.created_tables.contains(&t) || self.is_staged_index(idx) {
                continue;
            }
            let is_pk = section
                .catalog
                .catalog
                .table_def(latest_ver, t)
                .ok()
                .and_then(|d| d.primary_key_index)
                == Some(idx);
            if !is_pk && section.catalog.table(t).sink.index_complete(idx) {
                return abort_and_return(section, wal_hold, Error::SchemaChanged { table: t });
            }
        }

        // Fold uncommitted `nextval`/`setval` advances on staged sequences into `commit_ops`.
        let mut commit_ops = staged.ops.clone();
        if let Ok(overrides) = staged.staged_seq_overrides.lock() {
            for (key, updated_def) in overrides.iter() {
                for op in commit_ops.iter_mut().rev() {
                    match op {
                        CatalogChange::CreateSequence(d) | CatalogChange::AlterSequence(d)
                            if d.name == *key =>
                        {
                            *d = updated_def.clone();
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }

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
        debug_assert!(
            !cat_rec.change.has_staged_ids(),
            "engine bug: staged TableId/IndexId escaped into WAL CatalogRecord: {cat_rec:?}"
        );
        let cat_record = Record::Catalog(cat_rec.clone());

        let final_ts = if had_dml {
            let commit_ts = cat_ts.next();
            let txn_commit = rizzdb_log::TxnCommitRecord {
                commit_ts,
                txn_id: self.txn_id,
                catalog_version: cat_version,
                chunk_count: chunk_index,
                chunks_crc,
                mutations: Vec::new(),
            };
            let max_seqs_slice: Vec<(TableId, u64)> =
                max_seqs.iter().map(|(&t, &s)| (t, s)).collect();
            match crate::commit_fence::CommitFence::durable_commit_pair_chunked(
                engine,
                &mut section,
                &cat_rec,
                &txn_commit,
                &max_seqs_slice,
            ) {
                Ok(()) => {
                    if let Some(staged_b) = self.state.staged_blobs.as_mut() {
                        staged_b.mark_handed_off();
                        engine
                            .blobs
                            .record_committed(staged_b.entries_at(commit_ts));
                    }
                }
                Err(e @ Error::TransactionTooLarge { .. }) => {
                    return abort_and_return(section, wal_hold, e);
                }
                Err(Error::CommitOutcomeUnknown) => {
                    if let Some(staged_b) = self.state.staged_blobs.as_mut() {
                        staged_b.mark_handed_off();
                    }
                    drop(section);
                    drop(wal_hold);
                    return (Err(Error::CommitOutcomeUnknown), Some(trace));
                }
                Err(e) => {
                    drop(section);
                    drop(wal_hold);
                    return (Err(e), Some(trace));
                }
            }
            commit_ts
        } else {
            if let Err(e) = crate::commit_fence::CommitFence::durable_commit(
                engine,
                &mut section,
                &cat_record,
                "transactional_ddl",
            ) {
                return (Err(e), Some(trace));
            }
            cat_ts
        };

        // From here on, the WAL frame is durable: any unwind must poison the engine.
        let _poison = engine.poison_on_unwind();
        section.push_history(&cat_record);

        let mut next_snap = (*section.catalog).clone();
        let mut created_lsm_tables: Vec<TableId> = Vec::new();
        let mut pending_empty_bitmaps = Vec::new();
        let mut pending_bitmap_builds = Vec::new();
        let mut pending_empty_jbms = Vec::new();
        let mut pending_jbm_builds = Vec::new();
        let mut pending_empty_fts = Vec::new();
        let mut pending_fts_builds = Vec::new();
        let mut skip_derived_indexes: BTreeSet<IndexId> = BTreeSet::new();
        let mut dropped_indexes: Vec<IndexDef> = Vec::new();
        let mut pending_ordered_builds: Vec<(IndexDef, TableDef)> = Vec::new();
        let mut altered_existing_tables = false;

        let staged = self
            .state
            .staged_ddl
            .as_deref()
            .expect("staged_ddl checked above");

        for op in cat_rec.change.ops() {
            match op {
                CatalogChange::CreateTable(def) => {
                    let next_seq = max_seqs.get(&def.id).copied().unwrap_or(0);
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
                    let next_seq = max_seqs.get(&def.id).copied().unwrap_or(0);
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
                        if table.sink.index_added(idx_def, def, cat_ts).is_err() {
                            engine.poison();
                            return (Err(Error::CommitOutcomeUnknown), Some(trace));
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
                    let has_table_writes = max_seqs.contains_key(&idx_def.table);
                    match &idx_def.kind {
                        IndexKind::Ordered { .. } => {
                            if table_handle
                                .sink
                                .index_added(idx_def, &table_def, cat_ts)
                                .is_err()
                            {
                                engine.poison();
                                return (Err(Error::CommitOutcomeUnknown), Some(trace));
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
                            let live = engine.bitmap_segments.register_building(
                                idx_def.clone(),
                                positions,
                                final_ts,
                            );
                            skip_derived_indexes.insert(idx_def.id);
                            if is_created && !has_table_writes {
                                pending_empty_bitmaps.push((idx_def.clone(), live));
                            } else {
                                pending_bitmap_builds.push((idx_def.clone(), table_def, live));
                            }
                        }
                        IndexKind::Fulltext { columns } => {
                            let live = engine.fts.register_building(
                                idx_def.clone(),
                                columns.clone(),
                                final_ts,
                            );
                            skip_derived_indexes.insert(idx_def.id);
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
                            let live = engine.json_bitmaps.register_building(
                                idx_def.clone(),
                                *column,
                                final_ts,
                            );
                            skip_derived_indexes.insert(idx_def.id);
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
                    for store in engine.derived_stores() {
                        store.mark_dropped(old_def.id);
                    }
                    skip_derived_indexes.insert(old_def.id);
                    dropped_indexes.push(old_def);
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
                            skip_derived_indexes.insert(idx_entry.def.id);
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
                    if !staged.created_tables.contains(table) {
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
                        key: def.name.clone(),
                        def: Some(std::sync::Arc::new(def.clone())),
                    });
                }
                CatalogChange::DropView { name } => {
                    next_snap.catalog.add_view(crate::catalog::ViewEntry {
                        commit_ts: cat_ts,
                        version: cat_version,
                        key: name.clone(),
                        def: None,
                    });
                }
                CatalogChange::CreateSchema { name } => {
                    next_snap.catalog.add_schema(crate::catalog::SchemaEntry {
                        commit_ts: cat_ts,
                        version: cat_version,
                        key: std::sync::Arc::from(name.as_str()),
                        live: true,
                    });
                }
                CatalogChange::DropSchema { name } => {
                    next_snap.catalog.add_schema(crate::catalog::SchemaEntry {
                        commit_ts: cat_ts,
                        version: cat_version,
                        key: std::sync::Arc::from(name.as_str()),
                        live: false,
                    });
                }
                CatalogChange::CreateSequence(def) | CatalogChange::AlterSequence(def) => {
                    next_snap
                        .catalog
                        .add_sequence(crate::catalog::SequenceEntry {
                            commit_ts: cat_ts,
                            version: cat_version,
                            id: def.id,
                            key: def.name.clone(),
                            def: Some(std::sync::Arc::new(def.clone())),
                            value_only: false,
                        });
                }
                CatalogChange::DropSequence { id, name } => {
                    next_snap
                        .catalog
                        .add_sequence(crate::catalog::SequenceEntry {
                            commit_ts: cat_ts,
                            version: cat_version,
                            id: *id,
                            key: name.clone(),
                            def: None,
                            value_only: false,
                        });
                }
                CatalogChange::RenameIndex { index, name } => {
                    let mut def = next_snap
                        .catalog
                        .index_def(cat_version, *index)
                        .expect("validated index exists")
                        .clone();
                    def.name.clone_from(name);
                    next_snap.catalog.add_index(IndexEntry {
                        commit_ts: cat_ts,
                        version: cat_version,
                        def,
                    });
                }
                CatalogChange::CreateEnum(def) | CatalogChange::AlterEnum(def) => {
                    next_snap.catalog.add_enum(crate::catalog::EnumEntry {
                        commit_ts: cat_ts,
                        version: cat_version,
                        def: std::sync::Arc::new(def.clone()),
                    });
                }
                CatalogChange::DropEnum { id, .. } => {
                    next_snap.catalog.add_lifecycle(LifecycleEntry {
                        commit_ts: cat_ts,
                        version: cat_version,
                        change: Lifecycle::DropEnum(*id),
                    });
                }
                CatalogChange::SetComment { target, comment } => {
                    next_snap
                        .catalog
                        .comments
                        .push(crate::catalog::CommentEntry {
                            commit_ts: cat_ts,
                            version: cat_version,
                            target: target.clone(),
                            comment: comment.as_deref().map(Arc::from),
                        });
                }
                _ => {}
            }
        }
        for table in dml_fence_tables {
            next_snap
                .catalog
                .add_dml_fence(crate::catalog::DmlFenceEntry {
                    commit_ts: cat_ts,
                    version: cat_version,
                    table,
                });
        }

        let retired_build_jobs = engine.builds.apply_ddl_drops(
            dropped_indexes.iter().map(|idx| idx.id),
            staged.drop_index_failure.as_ref(),
            final_ts,
        );
        let previous = crate::catalog::swap_for_ddl(
            &engine.locks,
            &engine.catalog,
            &mut section.catalog,
            next_snap,
        );

        for old_idx in &dropped_indexes {
            if old_idx.is_unique() {
                section.unfence_unique_build(old_idx.table, old_idx.id);
            }
        }
        let mut had_dropped_tables = false;
        let mut invalidated_stats_tables = Vec::new();
        for op in &staged.ops {
            match op {
                CatalogChange::DropTable { table } => {
                    section.unfence_table_unique_builds(*table);
                    had_dropped_tables = true;
                    invalidated_stats_tables.push(*table);
                }
                CatalogChange::AlterTable { table, .. } => {
                    invalidated_stats_tables.push(*table);
                }
                _ => {}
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
        let need_build_pin = !pending_fts_builds.is_empty()
            || !pending_jbm_builds.is_empty()
            || !pending_bitmap_builds.is_empty();

        let mut mutated_lsm_tables: Vec<crate::table::LsmStorage> = Vec::new();
        let build_pin = if had_dml {
            if !conflict_summary.rows.is_empty()
                || !conflict_summary.key_tables.is_empty()
                || !conflict_summary.key_refs.is_empty()
                || !conflict_summary.ref_indexes.is_empty()
            {
                conflict_summary.commit_ts = final_ts;
                section.conflicts.record_chunked(conflict_summary);
                engine
                    .lsm_env
                    .counters
                    .set_conflict_bytes(section.conflicts.heap_bytes());
            }
            let real_tables: Vec<Arc<Table>> = touched_ids
                .iter()
                .map(|t| section.catalog.table(*t).clone())
                .collect();
            if engine.tasks.executor.is_some() {
                for t in &real_tables {
                    if let Some(s) = t.storage() {
                        mutated_lsm_tables.push(s.clone());
                    }
                }
            }
            let has_consumers = !section.subscriptions.is_empty();
            // Hold `chunked_publish = true` with `visible_ts` still at `cat_ts - 1` while we
            // drop `section` and stream authority L0 runs outside the commit lock.
            *engine.commit.chunked_publish.0.lock() = true;
            drop(section);
            drop(previous);

            let (spilled, writes) = self.state.overlay.take_for_chunked_commit();
            let pending_ch = Box::new(crate::pipeline::PendingChunked {
                commit_ts: final_ts,
                txn_id: self.txn_id,
                catalog_version: cat_version,
                spilled,
                writes,
                indexes: std::mem::take(&mut self.state.indexes),
                defs,
                ordered_ixs,
                wal_hold,
            });
            match engine.publish_chunked_ddl_unlocked(
                real_tables,
                pending_ch,
                &cat_record,
                has_consumers,
                need_build_pin,
                &skip_derived_indexes,
            ) {
                Ok(pin) => pin,
                Err(e) => {
                    self.release_row_locks();
                    self.state.write_mem_guard.clear();
                    self.state.spill_consumer = None;
                    drop(self.pin);
                    return (Err(e), Some(trace));
                }
            }
        } else {
            if !conflict_summary.key_refs.is_empty() || !conflict_summary.ref_indexes.is_empty() {
                conflict_summary.commit_ts = cat_ts;
                section.conflicts.record_chunked(conflict_summary);
                engine
                    .lsm_env
                    .counters
                    .set_conflict_bytes(section.conflicts.heap_bytes());
            }
            section.publish(&cat_record, &[]);
            engine
                .commit
                .visible_ts
                .store(final_ts.get(), Ordering::Release);
            let build_pin = need_build_pin.then(|| {
                crate::registry::SnapshotRegistry::pin_current(
                    &engine.snapshots.registry,
                    &engine.commit.visible_ts,
                    crate::registry::PinKind::Maintenance(
                        crate::registry::MaintenancePurpose::Build,
                    ),
                    &*engine.config.clock,
                )
            });
            drop(section);
            drop(previous);
            let _ = self.state.overlay.take_for_chunked_commit();
            build_pin
        };

        for table in invalidated_stats_tables {
            engine.clear_table_jsonb_path_stats(table);
        }
        self.release_row_locks();
        self.state.write_mem_guard.clear();
        self.state.spill_consumer = None;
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

        for (idx_def, table_def) in &pending_ordered_builds {
            engine.register_build(idx_def, table_def, cat_ts);
        }
        for (_idx_def, live) in pending_empty_bitmaps {
            engine.finish_empty_seg_build(&engine.bitmap_segments, final_ts, &live);
        }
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

        if can_help_ordered {
            for (idx_def, _) in &pending_ordered_builds {
                loop {
                    match engine.wait_index_ready(idx_def.id, Duration::from_millis(50)) {
                        Ok(_) => break,
                        Err(Error::NotCovered(_)) => continue,
                        Err(_) => break,
                    }
                }
            }
        }

        (Ok(Some(final_ts)), Some(trace))
    }
}
