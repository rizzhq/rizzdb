//! Bulk-load run building and installation for [`LsmAuthority`].

use rizzdb_core::{Error, Result, TableDef, Timestamp};
use rizzdb_log::files::FileId;
use rizzdb_log::manifest::{LsmEntry, LsmTree, RunRef};
use rizzdb_lsm::{LEVELS, Levels, Tree, Version};

use crate::authority::ManifestMutex;
use rizzdb_sync::sync::Ordering;

use super::bulk_sorter::{BulkEncoderPool, BulkKeySorter, OneShotReceiver, TryRecv, one_shot};
use super::{Handle, LsmAuthority, std_lock};

/// Output of [`LsmAuthority::bulk_load_write`].
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub struct BulkLoadRuns {
    /// Persisted row-tree runs at the deepest level.
    pub rows: Vec<RunRef>,
    /// Persisted primary-key index runs at the deepest level.
    pub keys: Vec<RunRef>,
    /// Out-of-row `.blb` files created during bulk ingestion.
    pub blobs: Vec<rizzdb_log::manifest::BlobEntry>,
    /// Total number of rows written.
    pub count: u64,
    /// Total encoded row payload bytes written.
    pub live_bytes: u64,
}

impl LsmAuthority {
    /// Whether this empty LSM/Column table can accept direct-run bulk ingestion (storage active,
    /// no rows, no memtable or run data, no attached secondary ordered indexes, not corrupt).
    pub fn can_bulk_load(&self) -> bool {
        if !self.storage.load(Ordering::Acquire) || self.any_corrupt.load(Ordering::Acquire) {
            return false;
        }
        if self.next_sequence.load(Ordering::Acquire) != 0
            || self.committed_next.load(Ordering::Acquire) != 0
        {
            return false;
        }
        if std_lock(&self.index_states)
            .keys()
            .any(|&id| Some(id) != self.def.primary_key_index)
        {
            return false;
        }
        if std_lock(&self.durability)
            .component
            .as_ref()
            .is_some_and(|e| {
                e.indexes
                    .iter()
                    .any(|ix| Some(ix.index) != self.def.primary_key_index)
            })
        {
            return false;
        }
        let root = self.load();
        root.mem.bytes == 0
            && root.mem.rows.version_count() == 0
            && root.frozen.is_empty()
            && root.uninstalled == 0
            && root
                .version
                .trees()
                .iter()
                .all(|t| t.runs().next().is_none())
    }

    /// Streams `rows` directly into sorted `Tree::Rows` and (when keyed) primary-key
    /// `Tree::Index(pk_id)` runs at `load_ts` using deep level group bounds (no WAL, no memtable,
    /// no L0 compaction). Validates every row against `def` and rejects duplicate primary keys
    /// before returning. Every created `FileId` is pushed to `files` (or `blob_files` for `.blb`)
    /// so the caller can retire them on error.
    ///
    /// When `rows_opts` uses column format and `executor` has background workers (ADR-0011),
    /// closed row groups are encoded (`GroupBuilder::finish`) in parallel on worker threads while
    /// the calling thread builds the next group and extracts primary keys.
    #[allow(clippy::too_many_arguments)]
    pub fn bulk_load_write(
        &self,
        def: &TableDef,
        load_ts: Timestamp,
        rows: impl IntoIterator<Item = Result<rizzdb_core::Row>>,
        manifest: &ManifestMutex,
        retire_queue: &rizzdb_log::checkpoint::RetireQueue,
        executor: Option<&dyn BulkEncoderPool>,
        max_key_buf_bytes: Option<usize>,
        inline_value_threshold: usize,
        cancel: Option<&dyn Fn() -> Result<()>>,
        files: &mut Vec<FileId>,
        spill_files: &mut Vec<FileId>,
        blob_files: &mut Vec<FileId>,
    ) -> Result<BulkLoadRuns> {
        let _consumer = self
            .env
            .memory
            .register_consumer(rizzdb_core::MemoryClass::MaintenanceRecovery);
        let schema = self.schema();
        let [_, deep] = self.group_bounds();
        let rows_opts = rizzdb_lsm::RunOptions {
            block_bytes: self.config.block_bytes.max(1),
            bloom_bits_per_key: self.config.bloom_bits_per_key,
            origin: rizzdb_lsm::Origin::Compaction,
            format: schema.format.clone(),
            compression: rizzdb_lsm::run::BlockCompression::Lz4,
            group_entries: deep.group_entries,
            group_bytes: deep.group_bytes,
            max_group_entries: deep.max_group_entries,
            max_group_bytes: deep.max_group_bytes,
            cluster_bytes: self.effective_cluster_bytes(),
        };
        let keys_opts = rizzdb_lsm::RunOptions {
            format: rizzdb_lsm::colblock::BlockFormat::Entries,
            ..rows_opts.clone()
        };
        let target = self.config.compaction().run_target_bytes.max(1);
        let slot_count = schema.slot_count();
        let configured_cap = max_key_buf_bytes.unwrap_or(16 * 1024 * 1024);
        let fair = _consumer.fair_budget(256 << 10);
        let mut key_buf_cap = if fair == u64::MAX {
            configured_cap.max(256 * 1024)
        } else {
            configured_cap
                .min(usize::try_from(fair).unwrap_or(usize::MAX))
                .max(4096)
        };
        let _bulk_mem_guard = if def.primary_key_index.is_none() {
            rizzdb_core::MemoryGuard::empty(
                self.env.memory.clone(),
                rizzdb_core::MemoryClass::MaintenanceRecovery,
            )
        } else {
            match self.env.memory.try_reserve(
                rizzdb_core::MemoryClass::MaintenanceRecovery,
                key_buf_cap as u64,
            ) {
                Some(g) => g,
                None => {
                    let rem = usize::try_from(
                        self.env
                            .memory
                            .remaining(rizzdb_core::MemoryClass::MaintenanceRecovery),
                    )
                    .unwrap_or(usize::MAX);
                    let shrunk = rem.min(key_buf_cap);
                    if shrunk >= 4096
                        && let Some(g) = self.env.memory.try_reserve(
                            rizzdb_core::MemoryClass::MaintenanceRecovery,
                            shrunk as u64,
                        )
                    {
                        key_buf_cap = shrunk;
                        g
                    } else {
                        return Err(self.env.memory.budget_exceeded_error(
                            rizzdb_core::MemoryClass::MaintenanceRecovery,
                            key_buf_cap as u64,
                        ));
                    }
                }
            }
        };

        let mut row_runs = Vec::new();
        let mut row_writer: Option<rizzdb_lsm::RunWriter> = None;
        let mut blob_writer: Option<rizzdb_log::blob::BlobFileWriter> = None;
        let mut blob_entries: Vec<rizzdb_log::manifest::BlobEntry> = Vec::new();
        let mut key_sorter = BulkKeySorter::new(
            &*self.env.vfs,
            self.def.id,
            def.primary_key_index.map(Tree::Index),
            slot_count,
            load_ts,
            keys_opts,
            target,
            key_buf_cap,
            manifest,
            retire_queue,
            spill_files,
            cancel,
        );
        let mut seq = 0u64;
        let mut live_bytes = 0u64;

        let externalize = |row: rizzdb_core::Row,
                           blob_writer: &mut Option<rizzdb_log::blob::BlobFileWriter>,
                           blob_entries: &mut Vec<rizzdb_log::manifest::BlobEntry>,
                           blob_files: &mut Vec<FileId>|
         -> Result<rizzdb_core::Row> {
            crate::blobs::check_row_value_sizes(&row)?;
            let mut any = false;
            for (i, v) in row.values().iter().enumerate() {
                let cid = rizzdb_core::ColumnId::new(u16::try_from(i).expect("columns fit u16"));
                if !def.is_key_column(cid)
                    && !def.is_dropped(cid)
                    && crate::blobs::blob_payload(v, inline_value_threshold).is_some()
                {
                    any = true;
                    break;
                }
            }
            if !any {
                return Ok(row);
            }
            let mut blobs: Vec<(u16, rizzdb_core::BlobKind, rizzdb_core::BlobRef)> =
                row.blobs().to_vec();
            let mut values = row.values().to_vec();
            for (i, val) in values.iter_mut().enumerate() {
                let slot = u16::try_from(i).expect("columns fit u16");
                let cid = rizzdb_core::ColumnId::new(slot);
                if def.is_key_column(cid) || def.is_dropped(cid) {
                    continue;
                }
                let Some((kind, bytes)) = crate::blobs::blob_payload(val, inline_value_threshold)
                else {
                    continue;
                };
                if blob_writer
                    .as_ref()
                    .is_some_and(|w| w.bytes_written() >= crate::blobs::BLOB_FILE_TARGET_BYTES)
                {
                    let w = blob_writer.take().expect("active blob writer");
                    let file = w.finish()?;
                    blob_entries.push(rizzdb_log::manifest::BlobEntry {
                        table: self.def.id,
                        file,
                        created_ts: load_ts,
                    });
                }
                if blob_writer.is_none() {
                    let fid = Self::allocate(manifest)?;
                    blob_files.push(fid);
                    *blob_writer = Some(rizzdb_log::blob::BlobFileWriter::create(
                        &*self.env.vfs,
                        fid,
                    )?);
                }
                let w = blob_writer.as_mut().expect("created above");
                let bref = w.append_blob(kind, bytes)?;
                *val = rizzdb_core::Value::Null;
                blobs.retain(|(s, _, _)| *s != slot);
                blobs.push((slot, kind, bref));
            }
            Ok(rizzdb_core::Row::with_blobs(values, blobs))
        };

        let workers = executor.map_or(0, BulkEncoderPool::concurrent_workers);
        if workers >= 1
            && let rizzdb_lsm::colblock::BlockFormat::Columns(ref specs) = rows_opts.format
        {
            let exec = executor.expect("workers >= 1 implies an executor");
            let n = (slot_count as usize).min(specs.len());
            let gb_specs: std::sync::Arc<[rizzdb_lsm::colblock::ColumnSpec]> = specs[..n].into();
            let bounds = rows_opts.group_bounds();
            let max_in_flight = workers.min(4);
            let mut gb = rizzdb_lsm::group::GroupBuilder::new(std::sync::Arc::clone(&gb_specs));
            let mut group_data_bytes = 0u64;
            let mut group_blob_ids: Vec<u64> = Vec::new();

            type EncodedGroup = (Vec<u8>, rizzdb_lsm::group::GroupMeta);
            // mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
            struct PendingGroup {
                rx: OneShotReceiver<EncodedGroup>,
                fallback: std::sync::Arc<std::sync::Mutex<Option<rizzdb_lsm::group::GroupBuilder>>>,
                data_bytes: u64,
                blob_ids: Vec<u64>,
            }
            let mut in_flight: std::collections::VecDeque<PendingGroup> =
                std::collections::VecDeque::with_capacity(max_in_flight + 1);

            let push_encoded = |bytes: Vec<u8>,
                                meta: rizzdb_lsm::group::GroupMeta,
                                g_data_bytes: u64,
                                g_blob_ids: &[u64],
                                row_writer: &mut Option<rizzdb_lsm::RunWriter>,
                                row_runs: &mut Vec<rizzdb_log::manifest::RunRef>,
                                files: &mut Vec<FileId>|
             -> Result<()> {
                if row_writer.is_none() {
                    let id = Self::allocate(manifest)?;
                    files.push(id);
                    *row_writer = Some(rizzdb_lsm::RunWriter::new(
                        &*self.env.vfs,
                        id,
                        Tree::Rows,
                        self.def.id,
                        slot_count,
                        rows_opts.clone(),
                    )?);
                }
                let w = row_writer.as_mut().expect("created above");
                if !g_blob_ids.is_empty() {
                    w.note_blob_ids(g_blob_ids.iter().copied());
                }
                w.push_encoded_group(bytes, meta, g_data_bytes)?;
                if w.bytes() >= target {
                    row_runs.push(row_writer.take().expect("open").finish()?);
                }
                Ok(())
            };

            let recv_pending = |p: PendingGroup| -> Result<(EncodedGroup, u64, Vec<u64>)> {
                let stolen = p
                    .fallback
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                let encoded = match stolen {
                    Some(mut b) => b.finish(false),
                    None => match p.rx.recv() {
                        Some(res) => res,
                        None => return Err(Error::Poisoned),
                    },
                };
                Ok((encoded, p.data_bytes, p.blob_ids))
            };

            for row in rows {
                let row = row?;
                def.check_row(&row)?;
                let row = externalize(row, &mut blob_writer, &mut blob_entries, blob_files)?;
                let rlen_usize = rizzdb_log::codec::row_len(&row);
                // Match single-row WAL commit record framing (31-byte CommitRecord header + 17-byte
                // Put mutation header) so direct-run bulk_load and WAL-logged fallback enforce the
                // same per-row limit and never emit > MAX_GROUP_BYTES 1-row groups.
                let single_commit_size = 48usize.saturating_add(rlen_usize);
                if single_commit_size > rizzdb_log::wal::MAX_RECORD {
                    return Err(Error::TransactionTooLarge {
                        size: single_commit_size,
                    });
                }
                let key = def.key_of(&row);
                let rlen = rlen_usize as u64;
                live_bytes += rlen;
                if gb.close_before_with_bytes(
                    seq,
                    Some(row.values().len()),
                    gb.entry_bytes_hint(seq, load_ts, Some(&row)),
                    &bounds,
                ) != rizzdb_lsm::group::Close::No
                {
                    let mut full_gb = std::mem::replace(
                        &mut gb,
                        rizzdb_lsm::group::GroupBuilder::new(std::sync::Arc::clone(&gb_specs)),
                    );
                    let g_bytes = std::mem::take(&mut group_data_bytes);
                    let g_blobs = std::mem::take(&mut group_blob_ids);
                    // Drain any already-finished front groups without blocking.
                    while let Some(front) = in_flight.front() {
                        match front.rx.try_recv() {
                            Ok((bytes, meta)) => {
                                let p = in_flight.pop_front().expect("non-empty");
                                push_encoded(
                                    bytes,
                                    meta,
                                    p.data_bytes,
                                    &p.blob_ids,
                                    &mut row_writer,
                                    &mut row_runs,
                                    files,
                                )?;
                            }
                            Err(TryRecv::Empty) => break,
                            Err(TryRecv::Closed) => {
                                let p = in_flight.pop_front().expect("non-empty");
                                let ((bytes, meta), d_bytes, b_ids) = recv_pending(p)?;
                                push_encoded(
                                    bytes,
                                    meta,
                                    d_bytes,
                                    &b_ids,
                                    &mut row_writer,
                                    &mut row_runs,
                                    files,
                                )?;
                            }
                        }
                    }
                    if in_flight.len() >= max_in_flight {
                        // All background workers are busy encoding earlier groups: encode this
                        // group on the calling thread in parallel with them, then drain earlier
                        // groups in strict FIFO order before appending ours.
                        let (my_bytes, my_meta) = full_gb.finish(false);
                        while let Some(p) = in_flight.pop_front() {
                            let ((bytes, meta), d_bytes, b_ids) = recv_pending(p)?;
                            push_encoded(
                                bytes,
                                meta,
                                d_bytes,
                                &b_ids,
                                &mut row_writer,
                                &mut row_runs,
                                files,
                            )?;
                        }
                        push_encoded(
                            my_bytes,
                            my_meta,
                            g_bytes,
                            &g_blobs,
                            &mut row_writer,
                            &mut row_runs,
                            files,
                        )?;
                    } else {
                        let (tx, rx) = one_shot();
                        // lock: leaf (bulk_load work-stealing fallback slot)
                        let fallback = std::sync::Arc::new(std::sync::Mutex::new(Some(full_gb)));
                        let worker_slot = std::sync::Arc::clone(&fallback);
                        exec.spawn_once(
                            self.def.id,
                            Box::new(move || {
                                let b = worker_slot
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .take();
                                if let Some(mut builder) = b {
                                    tx.send(builder.finish(false));
                                }
                            }),
                        );
                        in_flight.push_back(PendingGroup {
                            rx,
                            fallback,
                            data_bytes: g_bytes,
                            blob_ids: g_blobs,
                        });
                    }
                }
                if row.has_blobs() {
                    for fid in row.blob_file_ids() {
                        if !group_blob_ids.contains(&fid) {
                            group_blob_ids.push(fid);
                        }
                    }
                }
                gb.push(seq, load_ts, Some(&row))
                    .map_err(|reason| Error::StorageCorrupted {
                        file: format!("table-{}", self.def.id.get()),
                        offset: 0,
                        reason,
                    })?;
                group_data_bytes += rlen;
                if let Some(key) = key {
                    key_sorter.push(key, seq)?;
                }
                seq += 1;
            }
            // Encode the final partial group inline while workers complete earlier groups.
            let last_group =
                (!gb.is_empty()).then(|| (gb.finish(false), group_data_bytes, group_blob_ids));
            while let Some(p) = in_flight.pop_front() {
                let ((bytes, meta), d_bytes, b_ids) = recv_pending(p)?;
                push_encoded(
                    bytes,
                    meta,
                    d_bytes,
                    &b_ids,
                    &mut row_writer,
                    &mut row_runs,
                    files,
                )?;
            }
            if let Some(((bytes, meta), d_bytes, b_ids)) = last_group {
                push_encoded(
                    bytes,
                    meta,
                    d_bytes,
                    &b_ids,
                    &mut row_writer,
                    &mut row_runs,
                    files,
                )?;
            }
        } else {
            for row in rows {
                let row = row?;
                def.check_row(&row)?;
                let row = externalize(row, &mut blob_writer, &mut blob_entries, blob_files)?;
                let rlen_usize = rizzdb_log::codec::row_len(&row);
                let single_commit_size = 48usize.saturating_add(rlen_usize);
                if single_commit_size > rizzdb_log::wal::MAX_RECORD {
                    return Err(Error::TransactionTooLarge {
                        size: single_commit_size,
                    });
                }
                let key = def.key_of(&row);
                live_bytes += rlen_usize as u64;
                if row_writer.is_none() {
                    let id = Self::allocate(manifest)?;
                    files.push(id);
                    row_writer = Some(rizzdb_lsm::RunWriter::new(
                        &*self.env.vfs,
                        id,
                        Tree::Rows,
                        self.def.id,
                        slot_count,
                        rows_opts.clone(),
                    )?);
                }
                let w = row_writer.as_mut().expect("created above");
                let rk = rizzdb_lsm::key::row_key(seq);
                w.push_value(&rk, load_ts, Some(&rizzdb_lsm::RunValue::Row(row)))?;
                if w.bytes() >= target {
                    row_runs.push(row_writer.take().expect("open").finish()?);
                }
                if let Some(key) = key {
                    key_sorter.push(key, seq)?;
                }
                seq += 1;
            }
        }
        if let Some(w) = row_writer {
            row_runs.push(w.finish()?);
        }
        if let Some(w) = blob_writer {
            let file = w.finish()?;
            blob_entries.push(rizzdb_log::manifest::BlobEntry {
                table: self.def.id,
                file,
                created_ts: load_ts,
            });
        }
        if seq == 0 {
            return Ok(BulkLoadRuns {
                rows: Vec::new(),
                keys: Vec::new(),
                blobs: Vec::new(),
                count: 0,
                live_bytes: 0,
            });
        }

        let key_runs = key_sorter.finish(files)?;

        Ok(BulkLoadRuns {
            rows: row_runs,
            keys: key_runs,
            blobs: blob_entries,
            count: seq,
            live_bytes,
        })
    }

    /// Opens the runs written by [`Self::bulk_load_write`] into a `Version` placing them at the
    /// deepest level (`LEVELS - 1`) and builds the corresponding [`LsmEntry`].
    pub fn open_bulk_runs(
        &self,
        load_ts: Timestamp,
        built: &BulkLoadRuns,
    ) -> Result<(LsmEntry, Version)> {
        let id = self.def.id;
        let format = self.schema().format.clone();
        let mut entry = LsmEntry::empty(id, load_ts, built.count, built.live_bytes);
        let mut row_levels = vec![Vec::new(); LEVELS];
        row_levels[LEVELS - 1] = built.rows.clone();
        entry.rows = LsmTree { levels: row_levels };

        let open_tree = |tree: Tree, runs: &[RunRef]| -> Result<Levels> {
            let mut levels: Vec<Vec<Handle>> = vec![Vec::new(); LEVELS];
            for r in runs {
                levels[LEVELS - 1].push(self.env.open_run(r, tree, id, &format)?);
            }
            Levels::new(tree, id, levels)
        };
        let mut trees = vec![open_tree(Tree::Rows, &built.rows)?];
        if let Some(pk_id) = self.def.primary_key_index {
            let mut key_levels = vec![Vec::new(); LEVELS];
            key_levels[LEVELS - 1] = built.keys.clone();
            entry.indexes.push(rizzdb_log::manifest::IndexTreeEntry {
                index: pk_id,
                state: rizzdb_log::manifest::IndexTreeState::Backfilled,
                tree: LsmTree { levels: key_levels },
            });
            trees.push(open_tree(Tree::Index(pk_id), &built.keys)?);
        }
        let version = Version::from_trees(trees);
        Ok((entry, version))
    }

    /// Atomically reserves row sequences `0..count` for a direct-run bulk load if no concurrent
    /// transaction has allocated a sequence on this empty table yet (ADR-0051).
    pub fn try_claim_bulk_sequence(&self, count: u64) -> bool {
        self.next_sequence
            .compare_exchange(0, count, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Streams every row out of a staged direct-run bulk load `version` in batches of at most
    /// `batch_size`, used to fall back transparently to WAL-logged batched transactions if a
    /// concurrent commit or backup hold raced during `bulk_load_write` (ADR-0051).
    pub fn read_bulk_rows(
        version: &Version,
        load_ts: Timestamp,
        batch_size: usize,
        blob_reader: &dyn rizzdb_core::BlobReader,
        mut on_batch: impl FnMut(Vec<rizzdb_core::Row>) -> Result<()>,
    ) -> Result<()> {
        let mut cursor =
            rizzdb_lsm::MergeCursor::new(&[], version.rows(), std::ops::Bound::Unbounded)?;
        let mut batch = Vec::with_capacity(batch_size.min(65_536));
        let mut budget = rizzdb_core::ReadBudget::default();
        while let Some(kv) = cursor.next_key(load_ts)? {
            if let Some(rizzdb_lsm::RunValue::Row(row)) = kv.visible() {
                batch.push(crate::blobs::resolve_row_owned_budgeted(
                    row.clone(),
                    blob_reader,
                    &mut budget,
                )?);
                if batch.len() >= batch_size {
                    budget = rizzdb_core::ReadBudget::default();
                    on_batch(std::mem::replace(
                        &mut batch,
                        Vec::with_capacity(batch_size.min(65_536)),
                    ))?;
                }
            }
        }
        if !batch.is_empty() {
            on_batch(batch)?;
        }
        Ok(())
    }

    /// Publishes an already manifest-installed bulk load into the live in-memory authority.
    pub fn install_bulk_load(
        &self,
        entry: LsmEntry,
        version: Version,
        load_ts: Timestamp,
        wal_now: u64,
    ) {
        self.write_gen.fetch_add(1, Ordering::SeqCst);
        self.row_cache.clear();
        self.next_sequence
            .fetch_max(entry.next_sequence, Ordering::AcqRel);
        self.committed_next
            .fetch_max(entry.next_sequence, Ordering::AcqRel);
        self.live_bytes.store(entry.live_bytes, Ordering::Relaxed);
        self.durable_through
            .fetch_max(load_ts.get(), Ordering::AcqRel);
        self.replay_wal.fetch_max(wal_now, Ordering::Relaxed);
        {
            let mut d = std_lock(&self.durability);
            d.component = Some(entry);
            d.uninstalled.clear();
        }
        self.swap_version(version, None, 0);
        self.applied.store(load_ts.get(), Ordering::Release);
        self.write_gen.fetch_add(1, Ordering::SeqCst);
    }
}
