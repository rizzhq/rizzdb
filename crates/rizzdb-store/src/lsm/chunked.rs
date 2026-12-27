//! Direct sorted L0 run builder and atomic installer for chunked commits (`ADR-0081`).
//!
//! Instead of streaming a large transaction through the live active memtable (which pollutes
//! the memtable budget and produces mixed `[older, commit_ts]` + `[commit_ts, commit_ts]` L0
//! runs when older commits sit unflushed), [`ChunkedL0Builder`] writes sorted L0 `.run` files
//! (`Tree::Rows` in ascending `RowId` order plus each attached `Tree::Index(id)` via bounded
//! external merge sort) directly on disk at `min_ts == max_ts == commit_ts`. Before installing,
//! any non-empty pre-commit memtable (`< commit_ts`) is frozen and flushed first so every
//! installed L0 run strictly preserves L0 timestamp order.

use rizzdb_core::{FxMap, FxSet};
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::atomic::{AtomicU32, Ordering};

use rizzdb_core::{Error, IndexId, Result, Timestamp};
use rizzdb_log::Vfs;
use rizzdb_log::checkpoint::Checkpointer;
use rizzdb_log::files::{FileId, FileKind};
use rizzdb_log::manifest::{EditOp, ManifestEdit, RunRef, TableComponent};
use rizzdb_lsm::colblock::BlockFormat;
use rizzdb_lsm::key::row_key;
use rizzdb_lsm::{LEVELS, Levels, Origin, RunOptions, RunValue, RunWriter, Tree, Version};
use rizzdb_sync::locks::{LockClass, rank};

use super::flush::Uninstalled;
use super::{Handle, LsmAuthority, std_lock};
use crate::authority::{Applied, ComponentEdit, lock_manifest};

/// Target uncompressed block size for temporary index-sorter spill files (64 KiB).
const INDEX_SPILL_BLOCK_BYTES: usize = 64 * 1024;

/// Maximum open temporary spill runs before compacting within one `ChunkedIndexSorter`.
const MAX_INDEX_SPILL_FANIN: usize = 16;

/// Global monotonic sequence for temporary index-sorter `.tmp` spill filenames.
static CHUNKED_SPILL_SEQ: AtomicU32 = AtomicU32::new(1);

fn temp_index_spill_name(table_id: rizzdb_core::TableId, index_id: IndexId) -> String {
    let seq = CHUNKED_SPILL_SEQ.fetch_add(1, Ordering::Relaxed);
    // High bit set so it never collides with `TxnId`-keyed write-set spill files while still
    // matching `rizzdb_log::checkpoint::is_txn_spill_name` for crash cleanup.
    let tag = (1u64 << 63) | (u64::from(table_id.get()) << 32) | u64::from(index_id.get());
    format!("txn-spill-{tag:016x}-{seq:08x}.tmp")
}

fn spill_corrupt(file: &str, offset: u64, reason: impl Into<String>) -> Error {
    Error::StorageCorrupted {
        file: file.to_owned(),
        offset,
        reason: reason.into(),
    }
}

/// One temporary sorted spill file of `(key_bytes, Option<row_seq>)` entries.
struct IndexSpillFile {
    file: String,
    len: u64,
}

// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
struct IndexSpillCursor {
    file: String,
    rf: Box<dyn rizzdb_log::VfsReadFile>,
    file_len: u64,
    offset: u64,
    buf: Vec<u8>,
    pos: usize,
}

impl IndexSpillCursor {
    fn open(vfs: &dyn Vfs, spill: &IndexSpillFile) -> Result<Self> {
        let rf = vfs.open_read(&spill.file)?;
        Ok(Self {
            file: spill.file.clone(),
            rf,
            file_len: spill.len,
            offset: 0,
            buf: Vec::new(),
            pos: 0,
        })
    }

    fn next_item(&mut self) -> Result<Option<(Vec<u8>, Option<u64>)>> {
        if self.pos >= self.buf.len() {
            if self.offset >= self.file_len {
                return Ok(None);
            }
            let block_offset = self.offset;
            if self.offset + 8 > self.file_len {
                return Err(spill_corrupt(
                    &self.file,
                    block_offset,
                    "truncated spill block header",
                ));
            }
            let hdr = self.rf.read_at(self.offset, 8)?;
            if hdr.len() != 8 {
                return Err(spill_corrupt(
                    &self.file,
                    block_offset,
                    "short index spill block header read",
                ));
            }
            let block_len = u32::from_le_bytes(hdr[0..4].try_into().expect("4 bytes")) as usize;
            let want_crc = u32::from_le_bytes(hdr[4..8].try_into().expect("4 bytes"));
            self.offset += 8;
            if self.offset + block_len as u64 > self.file_len {
                return Err(spill_corrupt(
                    &self.file,
                    block_offset,
                    "truncated spill block body",
                ));
            }
            let buf = self.rf.read_at(self.offset, block_len)?;
            if buf.len() != block_len {
                return Err(spill_corrupt(
                    &self.file,
                    block_offset,
                    "short index spill block body read",
                ));
            }
            let got_crc = rizzdb_log::crc32c(&buf);
            if got_crc != want_crc {
                return Err(spill_corrupt(
                    &self.file,
                    block_offset,
                    format!(
                        "index spill block CRC-32C mismatch: got {got_crc:#010x}, expected {want_crc:#010x}"
                    ),
                ));
            }
            self.buf = buf;
            self.offset += block_len as u64;
            self.pos = 0;
        }
        let mut r = rizzdb_log::codec::Reader::new(&self.buf[self.pos..]);
        let start_rem = r.remaining();
        let klen = r
            .u32()
            .map_err(|e| spill_corrupt(&self.file, self.offset, e))? as usize;
        let key = r
            .bytes(klen)
            .map_err(|e| spill_corrupt(&self.file, self.offset, e))?
            .to_vec();
        let val = match r
            .u8()
            .map_err(|e| spill_corrupt(&self.file, self.offset, e))?
        {
            0 => None,
            1 => Some(
                r.u64()
                    .map_err(|e| spill_corrupt(&self.file, self.offset, e))?,
            ),
            t => {
                return Err(spill_corrupt(
                    &self.file,
                    self.offset,
                    format!("invalid index spill value tag {t}"),
                ));
            }
        };
        let consumed = start_rem - r.remaining();
        self.pos += consumed;
        Ok(Some((key, val)))
    }
}

fn write_index_spill_file(
    vfs: &dyn Vfs,
    file: String,
    entries: impl Iterator<Item = Result<(Vec<u8>, Option<u64>)>>,
) -> Result<IndexSpillFile> {
    let mut f = vfs.create(&file)?;
    let res = (|| -> Result<IndexSpillFile> {
        let mut offset = 0u64;
        let mut block = rizzdb_log::codec::Writer::with_capacity(INDEX_SPILL_BLOCK_BYTES);
        let flush = |f: &mut Box<dyn rizzdb_log::VfsFile>,
                     block: &mut rizzdb_log::codec::Writer,
                     offset: &mut u64|
         -> Result<()> {
            if block.byte_len() == 0 {
                return Ok(());
            }
            let bytes = std::mem::take(block).into_bytes();
            let len = u32::try_from(bytes.len()).expect("index spill block fits u32");
            let crc = rizzdb_log::crc32c(&bytes);
            let mut hdr = [0u8; 8];
            hdr[0..4].copy_from_slice(&len.to_le_bytes());
            hdr[4..8].copy_from_slice(&crc.to_le_bytes());
            f.append(&hdr)?;
            f.append(&bytes)?;
            *offset += 8 + u64::from(len);
            Ok(())
        };
        for item in entries {
            let (key, val) = item?;
            block.len(key.len());
            block.raw(&key);
            match val {
                None => block.u8(0),
                Some(seq) => {
                    block.u8(1);
                    block.u64(seq);
                }
            }
            if block.byte_len() >= INDEX_SPILL_BLOCK_BYTES {
                flush(&mut f, &mut block, &mut offset)?;
            }
        }
        flush(&mut f, &mut block, &mut offset)?;
        Ok(IndexSpillFile {
            file: file.clone(),
            len: offset,
        })
    })();
    drop(f);
    if res.is_err() {
        let _ = vfs.remove(&file);
    }
    res
}

/// Bounded-memory external sorter for one `Tree::Index(id)` during chunked L0 build (`ADR-0081`).
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
struct ChunkedIndexSorter {
    vfs: std::sync::Arc<dyn Vfs>,
    table_id: rizzdb_core::TableId,
    index_id: IndexId,
    buf_cap: usize,
    buf_bytes: usize,
    entries: Vec<(Vec<u8>, Option<u64>)>,
    spills: Vec<IndexSpillFile>,
}

impl Drop for ChunkedIndexSorter {
    fn drop(&mut self) {
        for s in &self.spills {
            let _ = self.vfs.remove(&s.file);
        }
    }
}

impl ChunkedIndexSorter {
    fn new(
        vfs: std::sync::Arc<dyn Vfs>,
        table_id: rizzdb_core::TableId,
        index_id: IndexId,
        buf_cap: usize,
    ) -> Self {
        Self {
            vfs,
            table_id,
            index_id,
            buf_cap: buf_cap.max(64 * 1024),
            buf_bytes: 0,
            entries: Vec::new(),
            spills: Vec::new(),
        }
    }

    fn push(&mut self, key: Vec<u8>, val: Option<u64>) -> Result<()> {
        self.buf_bytes = self.buf_bytes.saturating_add(key.len().saturating_add(32));
        self.entries.push((key, val));
        if self.buf_bytes >= self.buf_cap {
            self.spill_buffer()?;
        }
        Ok(())
    }

    fn sort_and_dedup_buffer(&mut self) {
        self.entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        // Every index entry within one commit carries a distinct `(tuple || row_seq)`, but keep
        // the put defensively if identical bytes ever appeared.
        self.entries.dedup_by(|later, earlier| {
            if earlier.0 == later.0 {
                if later.1.is_some() {
                    earlier.1 = later.1;
                }
                true
            } else {
                false
            }
        });
    }

    fn spill_buffer(&mut self) -> Result<()> {
        if self.entries.is_empty() {
            return Ok(());
        }
        self.sort_and_dedup_buffer();
        let file = temp_index_spill_name(self.table_id, self.index_id);
        let entries = std::mem::take(&mut self.entries);
        self.buf_bytes = 0;
        let spilled = write_index_spill_file(self.vfs.as_ref(), file, entries.into_iter().map(Ok))?;
        self.spills.push(spilled);
        if self.spills.len() >= MAX_INDEX_SPILL_FANIN {
            self.compact_spills()?;
        }
        Ok(())
    }

    fn compact_spills(&mut self) -> Result<()> {
        if self.spills.len() < 2 {
            return Ok(());
        }
        type IndexHeapItem = Reverse<(Vec<u8>, usize, Option<u64>)>;
        let mut cursors = Vec::with_capacity(self.spills.len());
        let mut heap: BinaryHeap<IndexHeapItem> = BinaryHeap::with_capacity(self.spills.len());
        for (i, s) in self.spills.iter().enumerate() {
            let mut c = IndexSpillCursor::open(self.vfs.as_ref(), s)?;
            if let Some((k, v)) = c.next_item()? {
                heap.push(Reverse((k, i, v)));
            }
            cursors.push(c);
        }
        let file = temp_index_spill_name(self.table_id, self.index_id);
        let iter = std::iter::from_fn(move || -> Option<Result<(Vec<u8>, Option<u64>)>> {
            let Reverse((key, idx, mut val)) = heap.pop()?;
            match cursors[idx].next_item() {
                Ok(Some((nk, nv))) => heap.push(Reverse((nk, idx, nv))),
                Ok(None) => {}
                Err(e) => return Some(Err(e)),
            }
            while let Some(Reverse((pk, _, _))) = heap.peek() {
                if *pk != key {
                    break;
                }
                let Reverse((_, didx, dval)) = heap.pop().expect("peeked");
                if dval.is_some() {
                    val = dval;
                }
                match cursors[didx].next_item() {
                    Ok(Some((nk, nv))) => heap.push(Reverse((nk, didx, nv))),
                    Ok(None) => {}
                    Err(e) => return Some(Err(e)),
                }
            }
            Some(Ok((key, val)))
        });
        let merged = write_index_spill_file(self.vfs.as_ref(), file, iter)?;
        let old = std::mem::replace(&mut self.spills, vec![merged]);
        for s in &old {
            let _ = self.vfs.remove(&s.file);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn finish(
        mut self,
        commit_ts: Timestamp,
        slot_count: u32,
        opts: &RunOptions,
        target_bytes: u64,
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
        files: &mut Vec<FileId>,
    ) -> Result<Vec<RunRef>> {
        if self.entries.is_empty() && self.spills.is_empty() {
            return Ok(Vec::new());
        }
        let tree = Tree::Index(self.index_id);
        let vfs = std::sync::Arc::clone(&self.vfs);
        let table_id = self.table_id;
        let mut runs = Vec::new();
        let mut writer: Option<RunWriter> = None;

        let mut emit = |key: &[u8], val: Option<u64>| -> Result<()> {
            if writer.is_none() {
                let id = LsmAuthority::allocate(manifest)?;
                files.push(id);
                writer = Some(RunWriter::new(
                    vfs.as_ref(),
                    id,
                    tree,
                    table_id,
                    slot_count,
                    opts.clone(),
                )?);
            }
            let w = writer.as_mut().expect("created above");
            let rv = val.map(RunValue::Owner);
            w.push_value(key, commit_ts, rv.as_ref())?;
            if w.bytes() >= target_bytes {
                runs.push(writer.take().expect("open").finish()?);
            }
            Ok(())
        };

        if self.spills.is_empty() {
            self.sort_and_dedup_buffer();
            for (k, v) in &self.entries {
                emit(k, *v)?;
            }
        } else {
            self.spill_buffer()?;
            type IndexHeapItem = Reverse<(Vec<u8>, usize, Option<u64>)>;
            let mut cursors = Vec::with_capacity(self.spills.len());
            let mut heap: BinaryHeap<IndexHeapItem> = BinaryHeap::with_capacity(self.spills.len());
            for (i, s) in self.spills.iter().enumerate() {
                let mut c = IndexSpillCursor::open(self.vfs.as_ref(), s)?;
                if let Some((k, v)) = c.next_item()? {
                    heap.push(Reverse((k, i, v)));
                }
                cursors.push(c);
            }
            while let Some(Reverse((key, idx, mut val))) = heap.pop() {
                if let Some((nk, nv)) = cursors[idx].next_item()? {
                    heap.push(Reverse((nk, idx, nv)));
                }
                while let Some(Reverse((pk, _, _))) = heap.peek() {
                    if *pk != key {
                        break;
                    }
                    let Reverse((_, didx, dval)) = heap.pop().expect("peeked");
                    if dval.is_some() {
                        val = dval;
                    }
                    if let Some((nk, nv)) = cursors[didx].next_item()? {
                        heap.push(Reverse((nk, didx, nv)));
                    }
                }
                emit(&key, val)?;
            }
        }
        if let Some(w) = writer {
            runs.push(w.finish()?);
        }
        Ok(runs)
    }
}

/// Direct sorted L0 run builder for one table of a chunked commit (`ADR-0081`).
///
/// Mutations must be pushed in strictly ascending `RowId` order. On [`Self::finish`], any
/// pre-commit memtable (`< commit_ts`) is frozen and flushed first, and the newly built
/// single-timestamp L0 runs (`min_ts == max_ts == commit_ts`) are installed atomically.
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
pub struct ChunkedL0Builder {
    lsm: std::sync::Arc<LsmAuthority>,
    commit_ts: Timestamp,
    stage_only: bool,
    slot_count: u32,
    rows_opts: RunOptions,
    keys_opts: RunOptions,
    target_bytes: u64,
    row_writer: Option<RunWriter>,
    row_runs: Vec<RunRef>,
    index_sorters: FxMap<IndexId, ChunkedIndexSorter>,
    files: Vec<FileId>,
    blob_ids: FxSet<FileId>,
    max_seq: u64,
    added_live_bytes: u64,
    removed_prev_bytes: u64,
    had_mutations: bool,
    installed: bool,
    _mem_guard: rizzdb_core::MemoryGuard,
    _consumer: rizzdb_core::ConsumerGuard,
}

impl Drop for ChunkedL0Builder {
    fn drop(&mut self) {
        if !self.installed && !self.files.is_empty() {
            let files = std::mem::take(&mut self.files);
            self.lsm.retire(files);
        }
    }
}

impl LsmAuthority {
    /// Begins building direct sorted L0 runs for a chunked commit at `commit_ts` (`ADR-0081`).
    ///
    /// When `stage_only` is `false` (live publish), [`ChunkedL0Builder::finish`] installs the
    /// runs atomically via `AddL0Runs` (when durable). When `stage_only` is `true` (crash
    /// recovery), runs are staged into `uninstalled` and `Version` for the recovery re-persist.
    pub fn begin_chunked_l0(
        self: &std::sync::Arc<Self>,
        commit_ts: Timestamp,
        stage_only: bool,
    ) -> ChunkedL0Builder {
        let consumer = self
            .env
            .memory
            .register_consumer(rizzdb_core::MemoryClass::MaintenanceRecovery);
        let schema = self.schema();
        let slot_count = schema.slot_count();
        let rows_opts = self.tuning_options(Origin::Flush, &schema.format);
        let keys_opts = self.tuning_options(Origin::Flush, &BlockFormat::Entries);
        let target_bytes = self.config.compaction().run_target_bytes.max(1);
        let attached: Vec<IndexId> = self
            .index_trees()
            .into_iter()
            .filter_map(|t| match t {
                Tree::Index(id) => Some(id),
                Tree::Rows => None,
            })
            .collect();
        let fair = consumer.fair_budget(256 << 10);
        let total_idx_cap = if fair == u64::MAX {
            8 * 1024 * 1024
        } else {
            (8 * 1024 * 1024)
                .min(usize::try_from(fair).unwrap_or(usize::MAX))
                .max(64 * 1024)
        };
        let row_reserve = match rows_opts.format {
            BlockFormat::Columns(_) => rows_opts.cluster_bytes as u64,
            BlockFormat::Entries => (rows_opts.block_bytes as u64).saturating_mul(4),
        };
        let mut per_idx_cap = if attached.is_empty() {
            0
        } else {
            (total_idx_cap / attached.len()).max(64 * 1024)
        };
        let reserve_bytes =
            row_reserve.saturating_add((per_idx_cap as u64).saturating_mul(attached.len() as u64));
        let mem_guard = if stage_only {
            // mem-mandatory: startup WAL replay chunked L0 row/index sort buffers
            self.env
                .memory
                .reserve_mandatory(rizzdb_core::MemoryClass::MaintenanceRecovery, reserve_bytes)
        } else if let Some(g) = self
            .env
            .memory
            .try_reserve(rizzdb_core::MemoryClass::MaintenanceRecovery, reserve_bytes)
        {
            g
        } else {
            let rem = self
                .env
                .memory
                .remaining(rizzdb_core::MemoryClass::MaintenanceRecovery);
            let idx_budget = usize::try_from(rem.saturating_sub(row_reserve)).unwrap_or(usize::MAX);
            if !attached.is_empty()
                && idx_budget >= attached.len().saturating_mul(64 * 1024)
                && let Some(shrunk_per) = idx_budget.checked_div(attached.len())
            {
                let shrunk_total = row_reserve
                    .saturating_add((shrunk_per as u64).saturating_mul(attached.len() as u64));
                if let Some(g) = self
                    .env
                    .memory
                    .try_reserve(rizzdb_core::MemoryClass::MaintenanceRecovery, shrunk_total)
                {
                    per_idx_cap = shrunk_per;
                    g
                } else {
                    per_idx_cap = 64 * 1024;
                    let min_total = row_reserve
                        .saturating_add((per_idx_cap as u64).saturating_mul(attached.len() as u64));
                    // mem-mandatory: post-WAL-sequence live chunked L0 publish minimal spill buffer
                    self.env
                        .memory
                        .reserve_mandatory(rizzdb_core::MemoryClass::MaintenanceRecovery, min_total)
                }
            } else {
                if !attached.is_empty() {
                    per_idx_cap = 64 * 1024;
                }
                let min_total = row_reserve
                    .saturating_add((per_idx_cap as u64).saturating_mul(attached.len() as u64));
                // mem-mandatory: post-WAL-sequence live chunked L0 publish minimal spill buffer
                self.env
                    .memory
                    .reserve_mandatory(rizzdb_core::MemoryClass::MaintenanceRecovery, min_total)
            }
        };
        let mut index_sorters = FxMap::with_capacity(attached.len());
        for idx_id in attached {
            index_sorters.insert(
                idx_id,
                ChunkedIndexSorter::new(
                    std::sync::Arc::clone(&self.env.vfs),
                    self.def.id,
                    idx_id,
                    per_idx_cap,
                ),
            );
        }
        ChunkedL0Builder {
            lsm: std::sync::Arc::clone(self),
            commit_ts,
            stage_only,
            slot_count,
            rows_opts,
            keys_opts,
            target_bytes,
            row_writer: None,
            row_runs: Vec::new(),
            index_sorters,
            files: Vec::new(),
            blob_ids: FxSet::new(),
            max_seq: 0,
            added_live_bytes: 0,
            removed_prev_bytes: 0,
            had_mutations: false,
            installed: false,
            _mem_guard: mem_guard,
            _consumer: consumer,
        }
    }
}

impl ChunkedL0Builder {
    /// Streams one `RowId`-ascending batch of mutations into the direct L0 writers.
    ///
    /// # Errors
    ///
    /// VFS or file-id allocation errors.
    pub fn push(
        &mut self,
        applied: &[Applied<'_>],
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
    ) -> Result<()> {
        for a in applied {
            let m = a.mutation;
            debug_assert_eq!(m.table, self.lsm.def.id, "mutation of another table");
            self.had_mutations = true;
            let seq = m.row_id.sequence;
            self.max_seq = self.max_seq.max(seq.saturating_add(1));

            if self.row_writer.is_none() {
                let id = LsmAuthority::allocate(manifest)?;
                self.files.push(id);
                self.row_writer = Some(RunWriter::new(
                    self.lsm.env.vfs.as_ref(),
                    id,
                    Tree::Rows,
                    self.lsm.def.id,
                    self.slot_count,
                    self.rows_opts.clone(),
                )?);
            }
            let w = self.row_writer.as_mut().expect("created above");
            let rk = row_key(seq);
            match a.row {
                Some(row) => {
                    if row.has_blobs() {
                        w.note_blob_ids(row.blobs().iter().map(|(_, _, b)| b.file_id));
                        for (_, _, b) in row.blobs() {
                            self.blob_ids.insert(FileId(b.file_id));
                        }
                    }
                    w.push_value(&rk, self.commit_ts, Some(&RunValue::Row(row.clone())))?;
                    self.added_live_bytes = self
                        .added_live_bytes
                        .saturating_add(rizzdb_log::codec::row_len(row) as u64);
                }
                None => {
                    w.push_value(&rk, self.commit_ts, None)?;
                }
            }
            if w.bytes() >= self.target_bytes {
                self.row_runs
                    .push(self.row_writer.take().expect("open").finish()?);
            }
            if let Some(prev) = a.prev {
                self.removed_prev_bytes =
                    self.removed_prev_bytes.saturating_add(u64::from(prev.len));
            }
            for d in a.index {
                if let Some(sorter) = self.index_sorters.get_mut(&d.index) {
                    if let Some(old) = &d.old {
                        sorter.push(old.as_bytes().to_vec(), None)?;
                    }
                    if let Some(new) = &d.new {
                        sorter.push(new.as_bytes().to_vec(), Some(seq))?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Finishes all L0 runs, drains any pre-commit memtables (`< commit_ts`), and installs the
    /// single-timestamp L0 runs atomically (`ADR-0081`).
    ///
    /// # Errors
    ///
    /// VFS, manifest, or run-shape errors (all un-installed files are retired on error).
    pub fn finish(mut self, manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>) -> Result<()> {
        if !self.had_mutations {
            self.installed = true;
            return Ok(());
        }
        if let Some(w) = self.row_writer.take() {
            self.row_runs.push(w.finish()?);
        }
        let mut out_runs: Vec<(Tree, RunRef)> =
            self.row_runs.drain(..).map(|r| (Tree::Rows, r)).collect();
        let sorters = std::mem::take(&mut self.index_sorters);
        let mut sorted_ids: Vec<IndexId> = sorters.keys().copied().collect();
        sorted_ids.sort();
        let mut sorters = sorters;
        for idx_id in sorted_ids {
            if let Some(sorter) = sorters.remove(&idx_id) {
                let idx_runs = sorter.finish(
                    self.commit_ts,
                    self.slot_count,
                    &self.keys_opts,
                    self.target_bytes,
                    manifest,
                    &mut self.files,
                )?;
                for r in idx_runs {
                    out_runs.push((Tree::Index(idx_id), r));
                }
            }
        }

        // Persist directory entries for every newly created `.run` file before any manifest edit
        // or checkpoint can reference them (matching `FlushJob` and `Compaction`).
        if !out_runs.is_empty() {
            self.lsm.env.vfs.sync_dir()?;
        }

        // Acquire the table's flush serializer (`rank::STORAGE_MAINT`) so no background flush can
        // race while we drain pre-commit memtables and install our chunked L0 runs.
        crate::assert_outside_commit_section();
        let _rank = rizzdb_sync::locks::ranked(rank::STORAGE_MAINT);
        let mut flush_state = std_lock(&self.lsm.flush);

        // 1. Freeze and flush any pre-commit memtable (`< commit_ts`) BEFORE installing our
        //    `[commit_ts, commit_ts]` runs so L0 timestamp order stays strictly monotonic.
        {
            let mut w = self.lsm.locks.lock(&self.lsm.writer, LockClass::Authority);
            if !w.is_empty() {
                let prev_ts = Timestamp::new(
                    self.lsm
                        .applied
                        .load(Ordering::Acquire)
                        .min(self.commit_ts.get().saturating_sub(1)),
                );
                self.lsm
                    .freeze_locked_with(&mut w, prev_ts, self.stage_only);
            }
        }
        while self
            .lsm
            .flush_locked_mandatory(&mut flush_state, manifest)?
        {}

        // 2. Drop runs for any index detached concurrently, then open handles outside `MANIFEST`.
        let attached = self.lsm.index_trees();
        let (keep, gone): (Vec<_>, Vec<_>) = out_runs
            .into_iter()
            .partition(|(t, _)| !matches!(t, Tree::Index(_)) || attached.contains(t));
        out_runs = keep;
        if !gone.is_empty() {
            self.lsm.retire(gone.iter().map(|(_, r)| r.file.id));
            self.files
                .retain(|f| gone.iter().all(|(_, r)| r.file.id != *f));
        }
        self.lsm.mark_flushed(&out_runs);
        let schema = self.lsm.schema();
        let mut handles: Vec<Handle> = Vec::with_capacity(out_runs.len());
        for (tree, run) in &out_runs {
            handles.push(
                self.lsm
                    .env
                    .open_run(run, *tree, self.lsm.def.id, &schema.format)?,
            );
        }

        // Ensure WAL is durable through `commit_ts` before any durable `AddL0Runs` manifest edit
        // raises `replay_from` to `commit_ts` (handles `Durability::Async` chunked commits).
        if !self.stage_only && self.lsm.storage.load(Ordering::Acquire) {
            self.lsm.env.make_durable(self.commit_ts)?;
        }

        let written: u64 = out_runs.iter().map(|(_, r)| r.file.len).sum();
        let row_bytes: u64 = out_runs
            .iter()
            .filter(|(t, _)| *t == Tree::Rows)
            .map(|(_, r)| r.file.len)
            .sum();
        let has_runs = !out_runs.is_empty();
        // 3. Apply live-byte / sequence / row-cache updates under `write_gen` Dekker bracket and
        //    install the runs under `MANIFEST`.
        let wal_now = self.lsm.env.wal_position();
        let (mut m, _mrank) = lock_manifest(manifest);
        let mut d = std_lock(&self.lsm.durability);
        let can_install_durable = !self.stage_only
            && d.component.is_some()
            && self.lsm.storage.load(Ordering::Acquire)
            && schema.changed_at.get() <= self.lsm.durable_through.load(Ordering::Acquire);

        let next_seq = self
            .lsm
            .committed_next
            .load(Ordering::Relaxed)
            .max(self.max_seq);
        let next_live = self
            .lsm
            .live_bytes
            .load(Ordering::Relaxed)
            .saturating_add(self.added_live_bytes)
            .saturating_sub(self.removed_prev_bytes);

        if can_install_durable {
            let indexes = self.lsm.index_list();
            let listed = |t: &Tree| match t {
                Tree::Index(i) => indexes.iter().any(|(x, _)| x == i),
                Tree::Rows => true,
            };
            let runs = d
                .uninstalled
                .iter()
                .flat_map(|u| u.runs.iter())
                .chain(&out_runs)
                .filter(|(t, _)| listed(t))
                .map(|(t, r)| (t.kind(), r.clone()))
                .collect();
            let mut needed_blob_ids = self.blob_ids.clone();
            if !d.uninstalled.is_empty() {
                let uninstalled_run_ids: FxSet<FileId> = d
                    .uninstalled
                    .iter()
                    .flat_map(|u| u.runs.iter())
                    .filter(|(t, _)| listed(t))
                    .map(|(_, r)| r.file.id)
                    .collect();
                let cur = self.lsm.load();
                for levels in cur.version.trees() {
                    for l in 0..LEVELS {
                        for h in levels.level(l) {
                            if uninstalled_run_ids.contains(&h.id()) {
                                for &bid in h.blob_ids() {
                                    needed_blob_ids.insert(FileId(bid));
                                }
                            }
                        }
                    }
                }
            }
            drop(d);
            let missing_blobs: Vec<rizzdb_log::manifest::BlobEntry> = self
                .lsm
                .env
                .blobs
                .entries_for_ids(&needed_blob_ids)
                .into_iter()
                .filter(|e| !m.current().blobs.contains_key(&e.file.id))
                .collect();
            let added_blob_ids: Vec<FileId> = missing_blobs.iter().map(|e| e.file.id).collect();
            let edit = ComponentEdit::AddL0Runs {
                indexes,
                runs,
                ts: self.commit_ts,
                next_sequence: next_seq,
                live_bytes: next_live,
            };
            let entry = if missing_blobs.is_empty() {
                self.lsm.install_edit(&mut m, &edit)?
            } else {
                let ops = vec![
                    EditOp::AddBlobs {
                        blobs: missing_blobs,
                    },
                    EditOp::Table {
                        table: self.lsm.def.id,
                        edit,
                    },
                ];
                m.install_edit(&ManifestEdit::new(ops))?;
                self.lsm.env.blobs.confirm_manifested(&added_blob_ids);
                match &m.current().tables[&self.lsm.def.id] {
                    TableComponent::Lsm(e) => e.clone(),
                    TableComponent::FullState(_) => {
                        unreachable!("an LSM edit yields an LSM entry")
                    }
                }
            };
            self.lsm.write_gen.fetch_add(1, Ordering::SeqCst);
            self.lsm.row_cache.clear();
            self.lsm
                .next_sequence
                .fetch_max(next_seq, Ordering::Relaxed);
            self.lsm
                .committed_next
                .fetch_max(next_seq, Ordering::Relaxed);
            self.lsm.live_bytes.store(next_live, Ordering::Relaxed);
            if self.removed_prev_bytes > 0 {
                self.lsm
                    .locks
                    .lock(&self.lsm.retained, LockClass::Authority)
                    .push(self.commit_ts, self.removed_prev_bytes);
            }
            self.lsm.replay_wal.fetch_max(wal_now, Ordering::Relaxed);
            self.lsm.installed_locked(&entry, &handles, None);
            self.lsm
                .applied
                .store(self.commit_ts.get(), Ordering::Release);
            self.lsm.write_gen.fetch_add(1, Ordering::SeqCst);
        } else {
            let cur = self.lsm.load();
            let mut trees = Vec::new();
            for levels in cur.version.trees() {
                let tree = levels.tree();
                let mut runs: Vec<Vec<Handle>> =
                    (0..LEVELS).map(|l| levels.level(l).to_vec()).collect();
                runs[0].splice(
                    0..0,
                    handles.iter().filter(|h| h.tree() == tree).rev().cloned(),
                );
                trees.push(Levels::new(tree, self.lsm.def.id, runs)?);
            }
            drop(cur);
            d.uninstalled.push(Uninstalled {
                freeze_ts: self.commit_ts,
                runs: out_runs,
            });
            let uninstalled = d.uninstalled.len();
            drop(d);
            self.lsm.write_gen.fetch_add(1, Ordering::SeqCst);
            self.lsm.row_cache.clear();
            self.lsm
                .next_sequence
                .fetch_max(next_seq, Ordering::Relaxed);
            self.lsm
                .committed_next
                .fetch_max(next_seq, Ordering::Relaxed);
            self.lsm.live_bytes.store(next_live, Ordering::Relaxed);
            if self.removed_prev_bytes > 0 {
                self.lsm
                    .locks
                    .lock(&self.lsm.retained, LockClass::Authority)
                    .push(self.commit_ts, self.removed_prev_bytes);
            }
            self.lsm
                .swap_version(Version::from_trees(trees), None, uninstalled);
            self.lsm
                .applied
                .store(self.commit_ts.get(), Ordering::Release);
            self.lsm.write_gen.fetch_add(1, Ordering::SeqCst);
        }
        if has_runs {
            self.lsm.flushes.fetch_add(1, Ordering::Relaxed);
            self.lsm
                .env
                .counters
                .flushes
                .fetch_add(1, Ordering::Relaxed);
            self.lsm
                .env
                .counters
                .flush_bytes
                .fetch_add(written, Ordering::Relaxed);
            self.lsm
                .env
                .counters
                .row_tree_bytes
                .fetch_add(row_bytes, Ordering::Relaxed);
        }
        drop(m);
        drop(flush_state);
        self.installed = true;
        // Transfer ownership of the files from `self.files` (now tracked by `RunHandle` / manifest).
        self.files.clear();
        let _ = FileKind::Run;
        Ok(())
    }
}
