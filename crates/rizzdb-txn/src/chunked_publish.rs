//! Commit-queue publication and bounded-memory chunked-transaction publish pipeline (`ADR-0081`).

use rizzdb_core::{Result, TableId, Timestamp};
use rizzdb_log::Record;
use rizzdb_sync::sync::Ordering;

use crate::table::Table;
use crate::{
    CommitGuard, ConsumerBatch, EngineInner, anatomy, bitmap_segments, catalog, fts, json_bitmap,
    pipeline,
};

impl EngineInner {
    /// Publishes ordinary commits from the queue's head in `commit_ts` order, stopping and
    /// returning the first publishable chunked commit (`ADR-0081`) together with whether any sync
    /// representation, sidecar, or subscription is attached, so the caller drops `CommitGuard`
    /// before streaming batches and flushing frozen memtables without violating lock order
    /// (`MAINTENANCE < COMMIT`) or `CheckedVfs`.
    pub(crate) fn publish_ready_or_chunked(
        &self,
        section: &mut CommitGuard<'_>,
    ) -> Option<(pipeline::Pending, bool)> {
        let mut published = false;
        let mut deferred_chunked = None;
        while section.queue.front().is_some_and(|h| {
            h.record.commit_ts().get() == self.commit.visible_ts.load(Ordering::Acquire) + 1
        }) {
            let Some(pending) =
                pipeline::next_publishable(&mut section.queue, &self.commit.durable_ts)
            else {
                break;
            };
            if pending.chunked.is_some() {
                // Derived indexes (bitmap, JSON bitmap, FTS) apply via `apply_prepared` and do
                // not consume `consumer_batches`; only live commit-stream subscriptions need them.
                let has_consumers = !section.subscriptions.is_empty();
                *self.commit.chunked_publish.0.lock() = true;
                deferred_chunked = Some((pending, has_consumers));
                break;
            }
            self.publish_one(section, pending);
            published = true;
        }
        pipeline::refresh_pending_sync(&section.queue, &self.commit.lowest_pending_sync);
        if published {
            section.mark(anatomy::CommitPhase::Publish);
        }
        deferred_chunked
    }

    /// Publishes a chunked commit (`ADR-0081`) with `CommitGuard` NOT held during the streaming
    /// authority apply + `flush_oldest` passes, then re-acquires `CommitGuard` to apply
    /// synchronous representations, sidecars, subscriptions, and advance `visible_ts`.
    pub(crate) fn publish_chunked_unlocked(&self, pending: pipeline::Pending, has_consumers: bool) {
        struct ClearChunkedPublish<'a>(&'a EngineInner);
        impl Drop for ClearChunkedPublish<'_> {
            fn drop(&mut self) {
                let mut g = self.0.commit.chunked_publish.0.lock();
                *g = false;
                self.0.commit.chunked_publish.1.notify_all();
            }
        }
        let _clear = ClearChunkedPublish(self);

        let pipeline::Pending {
            tables, chunked, ..
        } = pending;
        let ch = chunked.expect("publish_chunked_unlocked called for non-chunked pending");
        let commit_ts = ch.commit_ts;
        debug_assert_eq!(
            commit_ts.get(),
            self.commit.visible_ts.load(Ordering::Acquire) + 1,
            "published in commit_ts order"
        );
        let _poison = self.poison_on_unwind();
        assert!(
            self.config.test_inject_authority_panic() != Some(commit_ts),
            "injected authority panic"
        );

        // 0. Prepare segmented bitmap, JSON bitmap, and FTS deltas outside `CommitGuard` against
        //    pre-commit state (`commit_ts - 1`) before streaming mutations into the authorities.
        let empty_skip = std::collections::BTreeSet::new();
        let bitmap_deltas = match self.prepare_chunked_bitmap_deltas(&tables, &ch, &empty_skip) {
            Ok(d) => d,
            Err(_) => {
                self.poison();
                return;
            }
        };
        let jbm_deltas = match self.prepare_chunked_json_bitmap_deltas(&tables, &ch, &empty_skip) {
            Ok(d) => d,
            Err(_) => {
                self.poison();
                return;
            }
        };
        let fts_deltas = match self.prepare_chunked_fts_deltas(&tables, &ch, &empty_skip) {
            Ok(d) => d,
            Err(_) => {
                self.poison();
                return;
            }
        };

        // 1. Stream mutations in bounded batches into each table's LSM authority, flushing frozen
        //    memtables as `spill_only` L0 runs so RAM stays bounded by `memtable_bytes` and
        //    durable `replay_from` does not advance until the final chunk.
        if self.apply_chunked_to_authorities(&tables, &ch).is_err() {
            self.poison();
            return;
        }

        // 2. If any sync representation or subscription is attached, read the consumer
        //    batches BEFORE entering `CommitGuard` so no spill-file disk I/O happens inside the
        //    commit section (`CheckedVfs` invariant).
        let consumer_batches = if has_consumers {
            let max_bytes = ((self.config.lsm.memory_budget as usize) / 2).clamp(1 << 20, 64 << 20);
            match Self::collect_chunked_consumer_batches(&ch, max_bytes) {
                Ok(b) => b,
                Err(_) => {
                    self.poison();
                    return;
                }
            }
        } else {
            Some(Vec::new())
        };

        // 3. Re-acquire the commit section (without `bulk_gate` so a concurrent
        //    `commit_section_under_bulk_gate` waiting on `chunked_publish` cannot deadlock) to
        //    update sync representations, subscriptions, and atomically publish `visible_ts`.
        //    Re-check `has_unprepared_indexes` under `CommitGuard` (matching `commit_traced`):
        //    if a background derived-index build attached an index after Step 0, drop the section
        //    and re-prepare against `commit_ts - 1` before publishing.
        let written_ids: std::collections::BTreeSet<TableId> =
            tables.iter().map(|t| t.id).collect();
        let (mut section, bitmap_deltas, jbm_deltas, fts_deltas) = {
            let mut bitmap_deltas = bitmap_deltas;
            let mut jbm_deltas = jbm_deltas;
            let mut fts_deltas = fts_deltas;
            loop {
                let Some(section) = self.lock_section_mode(false) else {
                    return;
                };
                let need_derived_retry = self
                    .bitmap_segments
                    .has_unprepared_indexes(&written_ids, &bitmap_deltas)
                    || self
                        .json_bitmaps
                        .has_unprepared_indexes(&written_ids, &jbm_deltas)
                    || self.fts.has_unprepared_indexes(&written_ids, &fts_deltas);
                if !need_derived_retry {
                    break (section, bitmap_deltas, jbm_deltas, fts_deltas);
                }
                drop(section);
                bitmap_deltas = match self.prepare_chunked_bitmap_deltas(&tables, &ch, &empty_skip)
                {
                    Ok(d) => d,
                    Err(_) => {
                        self.poison();
                        return;
                    }
                };
                jbm_deltas =
                    match self.prepare_chunked_json_bitmap_deltas(&tables, &ch, &empty_skip) {
                        Ok(d) => d,
                        Err(_) => {
                            self.poison();
                            return;
                        }
                    };
                fts_deltas = match self.prepare_chunked_fts_deltas(&tables, &ch, &empty_skip) {
                    Ok(d) => d,
                    Err(_) => {
                        self.poison();
                        return;
                    }
                };
            }
        };
        section.set_kind(anatomy::SectionKind::Commit);
        let needs_maint = self.finish_chunked_publish(
            &mut section,
            commit_ts,
            consumer_batches,
            bitmap_deltas,
            jbm_deltas,
            fts_deltas,
        );
        if let Some(hold) = ch.wal_hold {
            hold.retain_until_flushed(commit_ts);
        }
        // Leader-drain any newly publishable ordinary commits before releasing `CommitGuard` and
        // waking threads parked in `wait_chunked_publish_done()` (`ADR-0081`).
        let mut drained_ordinary = false;
        while section.queue.front().is_some_and(|h| {
            h.chunked.is_none()
                && h.record.commit_ts().get() == self.commit.visible_ts.load(Ordering::Acquire) + 1
        }) {
            let Some(next) =
                pipeline::next_publishable(&mut section.queue, &self.commit.durable_ts)
            else {
                break;
            };
            self.publish_one(&mut section, next);
            drained_ordinary = true;
        }
        pipeline::refresh_pending_sync(&section.queue, &self.commit.lowest_pending_sync);
        if drained_ordinary {
            section.mark(anatomy::CommitPhase::Publish);
        }
        drop(section);
        if needs_maint {
            self.wake_bitmap_indexes();
        }
    }

    /// Streams a durably committed chunked DDL+DML transaction's rows into table authorities
    /// outside `CommitGuard` (while `chunked_publish == true` and `visible_ts == cat_ts - 1`),
    /// then re-acquires `CommitGuard` to apply existing derived-index deltas (skipping indexes in
    /// `skip_derived_indexes`, which were already registered `Building(commit_ts)` inside the
    /// first `CommitGuard` so concurrent ordinary commits capture deltas at `T > commit_ts`),
    /// publish `cat_record` + `consumer_batches`, pin `build_pin`, and advance `visible_ts`
    /// atomically from `cat_ts - 1` to `commit_ts`.
    pub(crate) fn publish_chunked_ddl_unlocked(
        &self,
        tables: Vec<std::sync::Arc<Table>>,
        ch: Box<pipeline::PendingChunked>,
        cat_record: &Record,
        has_consumers: bool,
        need_build_pin: bool,
        skip_derived_indexes: &std::collections::BTreeSet<rizzdb_core::IndexId>,
    ) -> Result<Option<crate::registry::SnapshotPin>> {
        struct ClearChunkedPublish<'a>(&'a EngineInner);
        impl Drop for ClearChunkedPublish<'_> {
            fn drop(&mut self) {
                let mut g = self.0.commit.chunked_publish.0.lock();
                *g = false;
                self.0.commit.chunked_publish.1.notify_all();
            }
        }
        let _clear = ClearChunkedPublish(self);

        let commit_ts = ch.commit_ts;
        debug_assert_eq!(
            commit_ts.get(),
            self.commit.visible_ts.load(Ordering::Acquire) + 2,
            "chunked DDL+DML commit publishes cat_ts + commit_ts atomically"
        );
        let _poison = self.poison_on_unwind();
        assert!(
            self.config.test_inject_authority_panic() != Some(commit_ts),
            "injected authority panic"
        );

        let bitmap_deltas =
            match self.prepare_chunked_bitmap_deltas(&tables, &ch, skip_derived_indexes) {
                Ok(d) => d,
                Err(_) => {
                    self.poison();
                    return Err(rizzdb_core::Error::CommitOutcomeUnknown);
                }
            };
        let jbm_deltas =
            match self.prepare_chunked_json_bitmap_deltas(&tables, &ch, skip_derived_indexes) {
                Ok(d) => d,
                Err(_) => {
                    self.poison();
                    return Err(rizzdb_core::Error::CommitOutcomeUnknown);
                }
            };
        let fts_deltas = match self.prepare_chunked_fts_deltas(&tables, &ch, skip_derived_indexes) {
            Ok(d) => d,
            Err(_) => {
                self.poison();
                return Err(rizzdb_core::Error::CommitOutcomeUnknown);
            }
        };

        if self.apply_chunked_to_authorities(&tables, &ch).is_err() {
            self.poison();
            return Err(rizzdb_core::Error::CommitOutcomeUnknown);
        }

        let consumer_batches = if has_consumers {
            let max_bytes = ((self.config.lsm.memory_budget as usize) / 2).clamp(1 << 20, 64 << 20);
            match Self::collect_chunked_consumer_batches(&ch, max_bytes) {
                Ok(b) => b,
                Err(_) => {
                    self.poison();
                    return Err(rizzdb_core::Error::CommitOutcomeUnknown);
                }
            }
        } else {
            Some(Vec::new())
        };

        let written_ids: std::collections::BTreeSet<TableId> =
            tables.iter().map(|t| t.id).collect();
        let (mut section, bitmap_deltas, jbm_deltas, fts_deltas) = {
            let mut bitmap_deltas = bitmap_deltas;
            let mut jbm_deltas = jbm_deltas;
            let mut fts_deltas = fts_deltas;
            loop {
                let Some(section) = self.lock_section_mode(false) else {
                    return Err(rizzdb_core::Error::CommitOutcomeUnknown);
                };
                let need_derived_retry = self
                    .bitmap_segments
                    .has_unprepared_indexes(&written_ids, &bitmap_deltas)
                    || self
                        .json_bitmaps
                        .has_unprepared_indexes(&written_ids, &jbm_deltas)
                    || self.fts.has_unprepared_indexes(&written_ids, &fts_deltas);
                if !need_derived_retry {
                    break (section, bitmap_deltas, jbm_deltas, fts_deltas);
                }
                drop(section);
                bitmap_deltas =
                    match self.prepare_chunked_bitmap_deltas(&tables, &ch, skip_derived_indexes) {
                        Ok(d) => d,
                        Err(_) => {
                            self.poison();
                            return Err(rizzdb_core::Error::CommitOutcomeUnknown);
                        }
                    };
                jbm_deltas = match self.prepare_chunked_json_bitmap_deltas(
                    &tables,
                    &ch,
                    skip_derived_indexes,
                ) {
                    Ok(d) => d,
                    Err(_) => {
                        self.poison();
                        return Err(rizzdb_core::Error::CommitOutcomeUnknown);
                    }
                };
                fts_deltas =
                    match self.prepare_chunked_fts_deltas(&tables, &ch, skip_derived_indexes) {
                        Ok(d) => d,
                        Err(_) => {
                            self.poison();
                            return Err(rizzdb_core::Error::CommitOutcomeUnknown);
                        }
                    };
            }
        };
        section.set_kind(anatomy::SectionKind::Ddl);

        // Emit `cat_record` only when `consumer_batches` fits the subscriber cap; otherwise
        // `finish_chunked_publish` cancels subscribers cleanly without delivering half of the pair.
        if consumer_batches.is_some() {
            section.publish(cat_record, &[]);
        }
        let needs_maint = self.finish_chunked_publish(
            &mut section,
            commit_ts,
            consumer_batches,
            bitmap_deltas,
            jbm_deltas,
            fts_deltas,
        );

        let build_pin = need_build_pin.then(|| {
            crate::registry::SnapshotRegistry::pin_current(
                &self.snapshots.registry,
                &self.commit.visible_ts,
                crate::registry::PinKind::Maintenance(crate::registry::MaintenancePurpose::Build),
                &*self.config.clock,
            )
        });

        if let Some(hold) = ch.wal_hold {
            hold.retain_until_flushed(commit_ts);
        }

        // Leader-drain any newly publishable ordinary commits waiting behind `commit_ts`.
        let mut drained_ordinary = false;
        while section.queue.front().is_some_and(|h| {
            h.chunked.is_none()
                && h.record.commit_ts().get() == self.commit.visible_ts.load(Ordering::Acquire) + 1
        }) {
            let Some(next) =
                pipeline::next_publishable(&mut section.queue, &self.commit.durable_ts)
            else {
                break;
            };
            self.publish_one(&mut section, next);
            drained_ordinary = true;
        }
        pipeline::refresh_pending_sync(&section.queue, &self.commit.lowest_pending_sync);
        if drained_ordinary {
            section.mark(anatomy::CommitPhase::Publish);
        }
        drop(section);
        if needs_maint {
            self.wake_bitmap_indexes();
        }
        Ok(build_pin)
    }

    /// Computes signed bitmap index deltas for a chunked commit outside `CommitGuard`, reading
    /// pre-images at `ch.commit_ts - 1` only for touched tables that have live non-skipped bitmap
    /// indexes.
    fn prepare_chunked_bitmap_deltas(
        &self,
        tables: &[std::sync::Arc<Table>],
        ch: &pipeline::PendingChunked,
        skip_indexes: &std::collections::BTreeSet<rizzdb_core::IndexId>,
    ) -> Result<bitmap_segments::PreparedBitmapCommit> {
        let active_tables: rizzdb_core::FxSet<TableId> = tables
            .iter()
            .filter(|t| {
                self.bitmap_segments
                    .indexes_of_table(t.id)
                    .into_iter()
                    .any(|live| !skip_indexes.contains(&live.def.id) && !live.is_dropped())
            })
            .map(|t| t.id)
            .collect();
        let mut prepared_indexes: std::collections::BTreeSet<rizzdb_core::IndexId> = tables
            .iter()
            .flat_map(|t| {
                self.bitmap_segments
                    .indexes_of_table(t.id)
                    .into_iter()
                    .map(|live| live.def.id)
            })
            .collect();
        prepared_indexes.extend(skip_indexes.iter().copied());
        if active_tables.is_empty() {
            return Ok(bitmap_segments::PreparedBitmapCommit {
                prepared_indexes,
                ..Default::default()
            });
        }
        let prev_ts = Timestamp::new(ch.commit_ts.get().saturating_sub(1));
        let table_map: rizzdb_core::FxMap<TableId, &std::sync::Arc<Table>> =
            tables.iter().map(|t| (t.id, t)).collect();
        let mut combined: std::collections::BTreeMap<
            rizzdb_core::IndexId,
            (
                rizzdb_index::segment::delta::BitmapDelta,
                Vec<u64>,
                Vec<u64>,
            ),
        > = std::collections::BTreeMap::new();
        let mut batch: std::collections::BTreeMap<
            (TableId, rizzdb_core::RowId),
            crate::txn::WriteOp,
        > = std::collections::BTreeMap::new();
        const CHUNK: usize = 4_096;
        let commit_ts = ch.commit_ts;

        let flush_batch =
            |batch: &mut std::collections::BTreeMap<
                (TableId, rizzdb_core::RowId),
                crate::txn::WriteOp,
            >,
             prepared_indexes: &mut std::collections::BTreeSet<rizzdb_core::IndexId>,
             combined: &mut std::collections::BTreeMap<
                rizzdb_core::IndexId,
                (
                    rizzdb_index::segment::delta::BitmapDelta,
                    Vec<u64>,
                    Vec<u64>,
                ),
            >|
             -> Result<()> {
                if batch.is_empty() {
                    return Ok(());
                }
                let resolved = crate::blobs::resolve_write_ops_for_cols(
                    batch,
                    |tid| {
                        let mut cols = Vec::new();
                        for live in self.bitmap_segments.indexes_of_table(tid) {
                            if skip_indexes.contains(&live.def.id) || live.is_dropped() {
                                continue;
                            }
                            cols.extend(live.def.bitmap_positions().iter().map(|p| p.column));
                        }
                        cols.sort();
                        cols.dedup();
                        cols
                    },
                    self.blob_reader.as_ref(),
                )?;
                let eff_batch = resolved.as_ref().unwrap_or(batch);
                let prep = self.bitmap_segments.prepare_for_writes_excluding(
                    eff_batch
                        .iter()
                        .map(|(&(t, id), op)| (t, id, op.as_seg_op())),
                    prev_ts,
                    skip_indexes,
                    |tid| {
                        ch.defs
                            .get(&tid)
                            .cloned()
                            .map(std::sync::Arc::new)
                            .ok_or(rizzdb_core::Error::UnknownTable { table: tid })
                    },
                    |tid| {
                        table_map
                            .get(&tid)
                            .map(|t| t.reader.clone())
                            .ok_or(rizzdb_core::Error::UnknownTable { table: tid })
                    },
                )?;
                prepared_indexes.extend(prep.prepared_indexes);
                for (idx_id, changes, skips) in prep.by_index {
                    let num_pos = skips.len();
                    let entry = combined.entry(idx_id).or_insert_with(|| {
                        (
                            rizzdb_index::segment::delta::BitmapDelta::empty(num_pos),
                            vec![0u64; num_pos],
                            vec![0u64; num_pos],
                        )
                    });
                    for ch_row in &changes {
                        for p_idx in 0..num_pos {
                            let old_v = ch_row.old_codes.as_ref().map(|v| &v[p_idx]);
                            let new_v = ch_row.new_codes.as_ref().map(|v| &v[p_idx]);
                            if old_v != new_v {
                                entry.2[p_idx] += 1;
                            }
                        }
                    }
                    if !changes.is_empty() {
                        entry.0.apply_batch(commit_ts, &changes);
                    }
                    for (dst, src) in entry.1.iter_mut().zip(skips) {
                        *dst += src;
                    }
                }
                batch.clear();
                Ok(())
            };

        if let Some(spilled) = &ch.spilled {
            let mut iter = spilled.merged_iter(&ch.writes)?;
            while let Some((t, id, op)) = iter.next_entry()? {
                if !active_tables.contains(&t) || matches!(op, crate::txn::WriteOp::Cancelled) {
                    continue;
                }
                batch.insert((t, id), op);
                if batch.len() >= CHUNK {
                    flush_batch(&mut batch, &mut prepared_indexes, &mut combined)?;
                }
            }
        } else {
            for (&(t, id), op) in &ch.writes {
                if !active_tables.contains(&t) || matches!(op, crate::txn::WriteOp::Cancelled) {
                    continue;
                }
                batch.insert((t, id), op.clone());
                if batch.len() >= CHUNK {
                    flush_batch(&mut batch, &mut prepared_indexes, &mut combined)?;
                }
            }
        }
        flush_batch(&mut batch, &mut prepared_indexes, &mut combined)?;
        Ok(bitmap_segments::PreparedBitmapCommit {
            prepared_indexes,
            by_index: Vec::new(),
            prebuilt_deltas: combined
                .into_iter()
                .map(|(id, (delta, skips, dirty))| (id, delta, (skips, dirty)))
                .collect(),
        })
    }

    /// Computes signed JSON bitmap index deltas for a chunked commit outside `CommitGuard`,
    /// reading pre-images at `ch.commit_ts - 1` only for touched tables with live non-skipped
    /// JSON bitmaps.
    fn prepare_chunked_json_bitmap_deltas(
        &self,
        tables: &[std::sync::Arc<Table>],
        ch: &pipeline::PendingChunked,
        skip_indexes: &std::collections::BTreeSet<rizzdb_core::IndexId>,
    ) -> Result<json_bitmap::PreparedJsonCommit> {
        let active_tables: rizzdb_core::FxSet<TableId> = tables
            .iter()
            .filter(|t| {
                self.json_bitmaps
                    .indexes_of(t.id)
                    .into_iter()
                    .any(|ix| !skip_indexes.contains(&ix.def.id) && !ix.is_dropped())
            })
            .map(|t| t.id)
            .collect();
        let mut prepared_indexes: std::collections::BTreeSet<rizzdb_core::IndexId> = tables
            .iter()
            .flat_map(|t| {
                self.json_bitmaps
                    .indexes_of(t.id)
                    .into_iter()
                    .map(|ix| ix.def.id)
            })
            .collect();
        prepared_indexes.extend(skip_indexes.iter().copied());
        if active_tables.is_empty() {
            return Ok(json_bitmap::PreparedJsonCommit {
                prepared_indexes,
                ..Default::default()
            });
        }
        let prev_ts = Timestamp::new(ch.commit_ts.get().saturating_sub(1));
        let table_map: rizzdb_core::FxMap<TableId, &std::sync::Arc<Table>> =
            tables.iter().map(|t| (t.id, t)).collect();
        let mut combined: std::collections::BTreeMap<
            rizzdb_core::IndexId,
            rizzdb_index::segment::json_bitmap::JsonBitmapDelta,
        > = std::collections::BTreeMap::new();
        let mut batch: std::collections::BTreeMap<
            (TableId, rizzdb_core::RowId),
            crate::txn::WriteOp,
        > = std::collections::BTreeMap::new();
        const CHUNK: usize = 4_096;
        let commit_ts = ch.commit_ts;

        let flush_batch =
            |batch: &mut std::collections::BTreeMap<
                (TableId, rizzdb_core::RowId),
                crate::txn::WriteOp,
            >,
             prepared_indexes: &mut std::collections::BTreeSet<rizzdb_core::IndexId>,
             combined: &mut std::collections::BTreeMap<
                rizzdb_core::IndexId,
                rizzdb_index::segment::json_bitmap::JsonBitmapDelta,
            >|
             -> Result<()> {
                if batch.is_empty() {
                    return Ok(());
                }
                let resolved = crate::blobs::resolve_write_ops_for_cols(
                    batch,
                    |tid| {
                        let mut cols: Vec<_> = self
                            .json_bitmaps
                            .indexes_of(tid)
                            .into_iter()
                            .filter(|ix| !skip_indexes.contains(&ix.def.id) && !ix.is_dropped())
                            .map(|ix| ix.spec)
                            .collect();
                        cols.sort();
                        cols.dedup();
                        cols
                    },
                    self.blob_reader.as_ref(),
                )?;
                let eff_batch = resolved.as_ref().unwrap_or(batch);
                let prep = self.json_bitmaps.prepare_for_writes_excluding(
                    eff_batch
                        .iter()
                        .map(|(&(t, id), op)| (t, id, op.as_seg_op())),
                    prev_ts,
                    skip_indexes,
                    |tid| {
                        ch.defs
                            .get(&tid)
                            .cloned()
                            .map(std::sync::Arc::new)
                            .ok_or(rizzdb_core::Error::UnknownTable { table: tid })
                    },
                    |tid| {
                        table_map
                            .get(&tid)
                            .map(|t| t.reader.clone())
                            .ok_or(rizzdb_core::Error::UnknownTable { table: tid })
                    },
                )?;
                prepared_indexes.extend(prep.prepared_indexes);
                for (idx_id, changes, ()) in prep.by_index {
                    let entry = combined.entry(idx_id).or_default();
                    entry.apply_batch(commit_ts, &changes);
                }
                batch.clear();
                Ok(())
            };

        if let Some(spilled) = &ch.spilled {
            let mut iter = spilled.merged_iter(&ch.writes)?;
            while let Some((t, id, op)) = iter.next_entry()? {
                if !active_tables.contains(&t) || matches!(op, crate::txn::WriteOp::Cancelled) {
                    continue;
                }
                batch.insert((t, id), op);
                if batch.len() >= CHUNK {
                    flush_batch(&mut batch, &mut prepared_indexes, &mut combined)?;
                }
            }
        } else {
            for (&(t, id), op) in &ch.writes {
                if !active_tables.contains(&t) || matches!(op, crate::txn::WriteOp::Cancelled) {
                    continue;
                }
                batch.insert((t, id), op.clone());
                if batch.len() >= CHUNK {
                    flush_batch(&mut batch, &mut prepared_indexes, &mut combined)?;
                }
            }
        }
        flush_batch(&mut batch, &mut prepared_indexes, &mut combined)?;
        Ok(json_bitmap::PreparedJsonCommit {
            prepared_indexes,
            by_index: Vec::new(),
            prebuilt_deltas: combined.into_iter().map(|(id, d)| (id, d, ())).collect(),
        })
    }

    /// Computes signed FTS index deltas for a chunked commit outside `CommitGuard`, reading
    /// pre-images at `ch.commit_ts - 1` only for touched tables with live non-skipped FTS indexes.
    fn prepare_chunked_fts_deltas(
        &self,
        tables: &[std::sync::Arc<Table>],
        ch: &pipeline::PendingChunked,
        skip_indexes: &std::collections::BTreeSet<rizzdb_core::IndexId>,
    ) -> Result<fts::PreparedFtsCommit> {
        let active_tables: rizzdb_core::FxSet<TableId> = tables
            .iter()
            .filter(|t| {
                self.fts
                    .indexes_of(t.id)
                    .into_iter()
                    .any(|ix| !skip_indexes.contains(&ix.def.id) && !ix.is_dropped())
            })
            .map(|t| t.id)
            .collect();
        let mut prepared_indexes: std::collections::BTreeSet<rizzdb_core::IndexId> = tables
            .iter()
            .flat_map(|t| self.fts.indexes_of(t.id).into_iter().map(|ix| ix.def.id))
            .collect();
        prepared_indexes.extend(skip_indexes.iter().copied());
        if active_tables.is_empty() {
            return Ok(fts::PreparedFtsCommit {
                prepared_indexes,
                ..Default::default()
            });
        }
        let prev_ts = Timestamp::new(ch.commit_ts.get().saturating_sub(1));
        let table_map: rizzdb_core::FxMap<TableId, &std::sync::Arc<Table>> =
            tables.iter().map(|t| (t.id, t)).collect();
        let mut combined: std::collections::BTreeMap<
            rizzdb_core::IndexId,
            rizzdb_index::segment::fulltext::FtsDelta,
        > = std::collections::BTreeMap::new();
        let mut batch: std::collections::BTreeMap<
            (TableId, rizzdb_core::RowId),
            crate::txn::WriteOp,
        > = std::collections::BTreeMap::new();
        const CHUNK: usize = 4_096;
        let commit_ts = ch.commit_ts;

        let flush_batch =
            |batch: &mut std::collections::BTreeMap<
                (TableId, rizzdb_core::RowId),
                crate::txn::WriteOp,
            >,
             prepared_indexes: &mut std::collections::BTreeSet<rizzdb_core::IndexId>,
             combined: &mut std::collections::BTreeMap<
                rizzdb_core::IndexId,
                rizzdb_index::segment::fulltext::FtsDelta,
            >|
             -> Result<()> {
                if batch.is_empty() {
                    return Ok(());
                }
                let resolved = crate::blobs::resolve_write_ops_for_cols(
                    batch,
                    |tid| {
                        let mut cols = Vec::new();
                        for ix in self.fts.indexes_of(tid) {
                            if skip_indexes.contains(&ix.def.id) || ix.is_dropped() {
                                continue;
                            }
                            cols.extend(ix.spec.iter().copied());
                        }
                        cols.sort();
                        cols.dedup();
                        cols
                    },
                    self.blob_reader.as_ref(),
                )?;
                let eff_batch = resolved.as_ref().unwrap_or(batch);
                let prep = self.fts.prepare_for_writes_excluding(
                    eff_batch
                        .iter()
                        .map(|(&(t, id), op)| (t, id, op.as_seg_op())),
                    prev_ts,
                    skip_indexes,
                    |tid| {
                        ch.defs
                            .get(&tid)
                            .cloned()
                            .map(std::sync::Arc::new)
                            .ok_or(rizzdb_core::Error::UnknownTable { table: tid })
                    },
                    |tid| {
                        table_map
                            .get(&tid)
                            .map(|t| t.reader.clone())
                            .ok_or(rizzdb_core::Error::UnknownTable { table: tid })
                    },
                )?;
                prepared_indexes.extend(prep.prepared_indexes);
                for (idx_id, changes, ()) in prep.by_index {
                    let entry = combined.entry(idx_id).or_default();
                    entry.apply_batch(commit_ts, &changes);
                }
                batch.clear();
                Ok(())
            };

        if let Some(spilled) = &ch.spilled {
            let mut iter = spilled.merged_iter(&ch.writes)?;
            while let Some((t, id, op)) = iter.next_entry()? {
                if !active_tables.contains(&t) || matches!(op, crate::txn::WriteOp::Cancelled) {
                    continue;
                }
                batch.insert((t, id), op);
                if batch.len() >= CHUNK {
                    flush_batch(&mut batch, &mut prepared_indexes, &mut combined)?;
                }
            }
        } else {
            for (&(t, id), op) in &ch.writes {
                if !active_tables.contains(&t) || matches!(op, crate::txn::WriteOp::Cancelled) {
                    continue;
                }
                batch.insert((t, id), op.clone());
                if batch.len() >= CHUNK {
                    flush_batch(&mut batch, &mut prepared_indexes, &mut combined)?;
                }
            }
        }
        flush_batch(&mut batch, &mut prepared_indexes, &mut combined)?;
        Ok(fts::PreparedFtsCommit {
            prepared_indexes,
            by_index: Vec::new(),
            prebuilt_deltas: combined.into_iter().map(|(id, d)| (id, d, ())).collect(),
        })
    }

    /// Reads `ch`'s mutations outside the commit section into one `Record::Commit` for active
    /// commit-stream subscribers (preserving dense-timestamp delivery). Returns `Ok(None)` if the
    /// materialized record would exceed `max_bytes`, signaling `finish_chunked_publish` to cancel
    /// subscribers rather than growing RAM without bound (`ADR-0081`).
    fn collect_chunked_consumer_batches(
        ch: &pipeline::PendingChunked,
        max_bytes: usize,
    ) -> Result<Option<Vec<ConsumerBatch>>> {
        let mut mutations: Vec<rizzdb_log::RowMutation> = Vec::new();
        let mut images: Vec<Option<rizzdb_core::Row>> = Vec::new();
        let mut total_bytes: usize = 0;

        let mut push_consumer =
            |t: TableId, id: rizzdb_core::RowId, op: crate::txn::WriteOp| -> bool {
                if matches!(op, crate::txn::WriteOp::Cancelled) {
                    return true;
                }
                let def = &ch.defs[&t];
                let (m, _, image, _) = crate::txn::commit::build_chunk_mutation(
                    t,
                    id,
                    op,
                    def,
                    &[],
                    &ch.indexes,
                    None,
                    false,
                )
                .expect("build_deltas=false never reads blobs");
                let row_bytes = match &m.op {
                    rizzdb_log::MutationOp::Put(row) => row
                        .values()
                        .iter()
                        .map(rizzdb_core::query_memory::value_bytes)
                        .sum::<usize>(),
                    _ => image.as_ref().map_or(0, |r| {
                        r.values()
                            .iter()
                            .map(rizzdb_core::query_memory::value_bytes)
                            .sum::<usize>()
                    }),
                };
                total_bytes = total_bytes.saturating_add(96 + row_bytes);
                if total_bytes > max_bytes {
                    return false;
                }
                mutations.push(m);
                images.push(image);
                true
            };
        if let Some(spilled) = &ch.spilled {
            let mut iter = spilled.merged_iter(&ch.writes)?;
            while let Some((t, id, op)) = iter.next_entry()? {
                if !push_consumer(t, id, op) {
                    return Ok(None);
                }
            }
        } else {
            for (&(t, id), op) in &ch.writes {
                if !push_consumer(t, id, op.clone()) {
                    return Ok(None);
                }
            }
        }
        if mutations.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let rec = rizzdb_log::Record::Commit(rizzdb_log::CommitRecord {
            commit_ts: ch.commit_ts,
            txn_id: ch.txn_id,
            catalog_version: ch.catalog_version,
            mutations,
        });
        Ok(Some(vec![(rec, images)]))
    }

    /// Streams `ch`'s write set directly into sorted L0 runs per touched LSM table
    /// (`CommitGuard` not held), draining any pre-commit memtable (`< commit_ts`) and installing
    /// each table's single-timestamp L0 runs atomically (`ADR-0081`).
    fn apply_chunked_to_authorities(
        &self,
        tables: &[std::sync::Arc<Table>],
        ch: &pipeline::PendingChunked,
    ) -> Result<()> {
        const APPLY_BATCH_ROWS: usize = 4096;
        let table_map: rizzdb_core::FxMap<TableId, &std::sync::Arc<Table>> =
            tables.iter().map(|t| (t.id, t)).collect();
        let mut cur_table: Option<TableId> = None;
        let mut cur_builder: Option<rizzdb_store::ChunkedL0Builder> = None;
        let mut mutations: Vec<rizzdb_log::RowMutation> = Vec::new();
        let mut prevs: Vec<Option<rizzdb_log::recovery::OwnedPrev>> = Vec::new();
        let mut images: Vec<Option<rizzdb_core::Row>> = Vec::new();
        let mut deltas: Vec<Vec<crate::authority::IndexDelta>> = Vec::new();

        let flush_batch = |table_id: TableId,
                           cur_builder: &mut Option<rizzdb_store::ChunkedL0Builder>,
                           mutations: &mut Vec<rizzdb_log::RowMutation>,
                           prevs: &mut Vec<Option<rizzdb_log::recovery::OwnedPrev>>,
                           images: &mut Vec<Option<rizzdb_core::Row>>,
                           deltas: &mut Vec<Vec<crate::authority::IndexDelta>>|
         -> Result<()> {
            if mutations.is_empty() {
                return Ok(());
            }
            let table = table_map
                .get(&table_id)
                .expect("engine bug: chunked commit table missing handle");
            let applied: Vec<crate::authority::Applied<'_>> = mutations
                .iter()
                .zip(prevs.iter())
                .zip(images.iter())
                .zip(deltas.iter())
                .map(|(((m, p), image), index)| {
                    let prev = p.as_ref().map(|p| crate::authority::Prev {
                        len: p.len,
                        key: p.key.as_ref(),
                    });
                    crate::authority::Applied::new(m, image.as_ref(), prev).with_index(index)
                })
                .collect();
            table.note_mutation(ch.commit_ts);
            if let Some(lsm) = table.storage() {
                let b =
                    cur_builder.get_or_insert_with(|| lsm.begin_chunked_l0(ch.commit_ts, false));
                b.push(&applied, &self.checkpoint.manifest)?;
            } else {
                table.sink.apply(ch.commit_ts, &applied);
            }
            mutations.clear();
            prevs.clear();
            images.clear();
            deltas.clear();
            Ok(())
        };

        let finish_table =
            |cur_builder: &mut Option<rizzdb_store::ChunkedL0Builder>| -> Result<()> {
                if let Some(b) = cur_builder.take() {
                    b.finish(&self.checkpoint.manifest)?;
                    self.reconcile_memory_budget();
                }
                Ok(())
            };

        let mut push_entry =
            |t: TableId, id: rizzdb_core::RowId, op: crate::txn::WriteOp| -> Result<()> {
                if matches!(op, crate::txn::WriteOp::Cancelled) {
                    return Ok(());
                }
                if cur_table.is_some_and(|ct| ct != t) {
                    let prev_t = cur_table.expect("checked Some");
                    flush_batch(
                        prev_t,
                        &mut cur_builder,
                        &mut mutations,
                        &mut prevs,
                        &mut images,
                        &mut deltas,
                    )?;
                    finish_table(&mut cur_builder)?;
                }
                cur_table = Some(t);
                let def = ch
                    .defs
                    .get(&t)
                    .expect("engine bug: chunked commit missing TableDef");
                let ixs = ch.ordered_ixs.get(&t).map_or(&[][..], Vec::as_slice);
                let (m, prev, image, delta) = crate::txn::commit::build_chunk_mutation(
                    t,
                    id,
                    op,
                    def,
                    ixs,
                    &ch.indexes,
                    Some(self.blob_reader.as_ref()),
                    true,
                )?;
                mutations.push(m);
                prevs.push(prev);
                images.push(image);
                deltas.push(delta);
                if mutations.len() >= APPLY_BATCH_ROWS {
                    flush_batch(
                        t,
                        &mut cur_builder,
                        &mut mutations,
                        &mut prevs,
                        &mut images,
                        &mut deltas,
                    )?;
                }
                Ok(())
            };

        if let Some(spilled) = &ch.spilled {
            let mut iter = spilled.merged_iter(&ch.writes)?;
            while let Some((t, id, op)) = iter.next_entry()? {
                push_entry(t, id, op)?;
            }
        } else {
            for (&(t, id), op) in &ch.writes {
                push_entry(t, id, op.clone())?;
            }
        }
        if let Some(last_t) = cur_table {
            flush_batch(
                last_t,
                &mut cur_builder,
                &mut mutations,
                &mut prevs,
                &mut images,
                &mut deltas,
            )?;
            finish_table(&mut cur_builder)?;
        }
        Ok(())
    }

    /// Completes a chunked commit inside `CommitGuard`: applies pre-read consumer batches
    /// (zero spill-file disk I/O inside the commit section) and publishes `visible_ts`.
    fn finish_chunked_publish(
        &self,
        section: &mut CommitGuard<'_>,
        commit_ts: Timestamp,
        consumer_batches: Option<Vec<(rizzdb_log::Record, Vec<Option<rizzdb_core::Row>>)>>,
        bitmap_deltas: bitmap_segments::PreparedBitmapCommit,
        jbm_deltas: json_bitmap::PreparedJsonCommit,
        fts_deltas: fts::PreparedFtsCommit,
    ) -> bool {
        let mut needs_maint = false;
        let mut retired = Vec::new();
        let mut retired_jbm = Vec::new();
        let mut retired_fts = Vec::new();
        catalog::publish(
            &self.commit.visible_ts,
            commit_ts,
            || {},
            || {
                section.mark(anatomy::CommitPhase::Authority);
                let (r, m) = self
                    .bitmap_segments
                    .apply_prepared(commit_ts, bitmap_deltas);
                retired = r;
                needs_maint |= m;
                let (rj, mj) = self.json_bitmaps.apply_prepared(commit_ts, jbm_deltas);
                retired_jbm = rj;
                needs_maint |= mj;
                let (rf, mf) = self.fts.apply_prepared(commit_ts, fts_deltas);
                retired_fts = rf;
                needs_maint |= mf;
                match &consumer_batches {
                    Some(batches) => {
                        for (rec, images) in batches {
                            section.publish(rec, images);
                        }
                    }
                    None => {
                        // Chunked commit exceeded the consumer batch memory cap: cancel and
                        // disconnect subscribers rather than buffering an unbounded commit in RAM.
                        for sub in section.subscriptions.drain(..) {
                            sub.cancel();
                        }
                    }
                }
                section.mark(anatomy::CommitPhase::SyncApply);
                section.mark(anatomy::CommitPhase::Subscription);
            },
        );
        if !retired.is_empty() {
            section.defer_drop(retired);
        }
        if !retired_jbm.is_empty() {
            section.defer_drop(retired_jbm);
        }
        if !retired_fts.is_empty() {
            section.defer_drop(retired_fts);
        }
        needs_maint
    }

    /// Publishes one sequenced commit: apply to the authorities (an unwind poisons), apply
    /// prepared derived-index deltas, push to the commit stream, and publish `visible_ts`.
    fn publish_one(&self, section: &mut CommitGuard<'_>, pending: pipeline::Pending) {
        debug_assert!(
            pending.chunked.is_none(),
            "chunked commits publish via publish_chunked_unlocked"
        );
        let pipeline::Pending {
            record,
            prevs,
            images,
            deltas,
            bitmap_deltas,
            fts_deltas,
            jbm_deltas,
            tables,
            ..
        } = pending;
        let commit_ts = record.commit_ts();
        debug_assert_eq!(
            commit_ts.get(),
            self.commit.visible_ts.load(Ordering::Acquire) + 1,
            "published in commit_ts order"
        );
        let _poison = self.poison_on_unwind();
        // Touched-only (docs/internals/storage-and-wal.md): the tables `prepare` resolved, no catalog lookup.
        let mut needs_maint = false;
        let mut retired = Vec::new();
        let mut retired_jbm = Vec::new();
        let mut retired_fts = Vec::new();
        catalog::publish(
            &self.commit.visible_ts,
            commit_ts,
            || {
                assert!(
                    self.config.test_inject_authority_panic() != Some(commit_ts),
                    "injected authority panic"
                );
                if let Record::Commit(c) = &record {
                    catalog::apply_commit(&tables, c, &prevs, &images, &deltas);
                }
            },
            || {
                section.mark(anatomy::CommitPhase::Authority);
                let has_sync = !bitmap_deltas.is_empty()
                    || !jbm_deltas.is_empty()
                    || !fts_deltas.by_index.is_empty()
                    || !fts_deltas.prebuilt_deltas.is_empty();
                let sync_started = has_sync.then(|| self.config.clock.now());
                let sync_muts: u64 = bitmap_deltas
                    .by_index
                    .iter()
                    .map(|(_, c, _)| c.len() as u64)
                    .sum::<u64>()
                    .saturating_add(
                        jbm_deltas
                            .by_index
                            .iter()
                            .map(|(_, c, _)| c.len() as u64)
                            .sum(),
                    )
                    .saturating_add(
                        fts_deltas
                            .by_index
                            .iter()
                            .map(|(_, c, _)| c.len() as u64)
                            .sum(),
                    );
                let (r, m) = self
                    .bitmap_segments
                    .apply_prepared(commit_ts, bitmap_deltas);
                retired = r;
                needs_maint |= m;
                let (rj, mj) = self.json_bitmaps.apply_prepared(commit_ts, jbm_deltas);
                retired_jbm = rj;
                needs_maint |= mj;
                let (rf, mf) = self.fts.apply_prepared(commit_ts, fts_deltas);
                retired_fts = rf;
                needs_maint |= mf;
                if let Some(t0) = sync_started {
                    let nanos =
                        u64::try_from(self.config.clock.now().saturating_since(t0).as_nanos())
                            .unwrap_or(u64::MAX);
                    self.reps
                        .sync_stats
                        .applies
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    self.reps
                        .sync_stats
                        .apply_mutations
                        .fetch_add(sync_muts, std::sync::atomic::Ordering::Relaxed);
                    self.reps
                        .sync_stats
                        .apply_nanos
                        .fetch_add(nanos, std::sync::atomic::Ordering::Relaxed);
                }
                section.mark(anatomy::CommitPhase::SyncApply);
                section.publish(&record, &images);
                section.mark(anatomy::CommitPhase::Subscription);
            },
        );
        if !retired.is_empty() {
            section.defer_drop(retired);
        }
        if !retired_jbm.is_empty() {
            section.defer_drop(retired_jbm);
        }
        if !retired_fts.is_empty() {
            section.defer_drop(retired_fts);
        }
        if needs_maint {
            self.wake_bitmap_indexes();
        }
    }
}
