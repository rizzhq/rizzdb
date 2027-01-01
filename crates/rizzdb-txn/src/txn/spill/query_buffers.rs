//! Bounded-memory spill buffers and streaming operator spill files (`ADR-0081`, `ADR-0113`).

use std::sync::Arc;

use rizzdb_core::{Error, Result, RowId, TxnId};
use rizzdb_log::FilePool;
#[cfg(test)]
use rizzdb_log::Vfs;
use rizzdb_log::codec::{Reader, Writer, get_row, put_row};

use super::SPILL_BLOCK_BYTES;
use super::frame::{
    QUERY_SPILL_CHUNK_HDR, QUERY_SPILL_MAGIC, SPILL_MAGIC_LEN, SpillFrameWriter, TXN_SPILL_MAGIC,
    check_spill_magic, query_spill_chunk_crc, read_crc_frame_seq, spill_corrupt, spill_filename,
};

/// Bounded-memory buffer of [`RowId`]s that stays in memory up to `fair_budget` (capped by
/// `threshold_bytes`) and spills to a private `txn-spill-*.tmp` file on the engine's
/// [`rizzdb_log::Vfs`] above it (`ADR-0081`, `ADR-0113`).
pub struct IdSpillBuffer {
    pool: Arc<FilePool>,
    pub(super) file_name: String,
    threshold_bytes: usize,
    mem: Vec<RowId>,
    spilled_file: Option<SpillFrameWriter>,
    file_created: bool,
    poisoned: bool,
    spilled_count: u64,
    spilled_len: u64,
    mem_guard: rizzdb_core::MemoryGuard,
    consumer: Option<rizzdb_core::ConsumerGuard>,
}

impl std::fmt::Debug for IdSpillBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdSpillBuffer")
            .field("mem", &self.mem.len())
            .field("spilled_count", &self.spilled_count)
            .finish()
    }
}

impl Drop for IdSpillBuffer {
    fn drop(&mut self) {
        self.spilled_file.take();
        if self.file_created {
            self.pool.forget_named(&self.file_name);
            let _ = self.pool.vfs().remove(&self.file_name);
        }
    }
}

impl IdSpillBuffer {
    pub(crate) fn new(
        pool: Arc<FilePool>,
        txn_id: TxnId,
        seq: u32,
        threshold_bytes: usize,
        memory: Arc<rizzdb_core::MemoryManager>,
    ) -> Self {
        let consumer = memory.register_consumer(rizzdb_core::MemoryClass::TxnSpill);
        Self {
            pool,
            file_name: spill_filename(txn_id, seq),
            threshold_bytes: threshold_bytes.max(1024 * std::mem::size_of::<RowId>()),
            mem: Vec::new(),
            spilled_file: None,
            file_created: false,
            poisoned: false,
            spilled_count: 0,
            spilled_len: 0,
            mem_guard: rizzdb_core::MemoryGuard::empty(memory, rizzdb_core::MemoryClass::TxnSpill),
            consumer: Some(consumer),
        }
    }

    fn check_poisoned(&self) -> Result<()> {
        if self.poisoned {
            return Err(Error::io(
                "write",
                self.file_name.clone(),
                "spill buffer poisoned after an earlier write error",
            ));
        }
        Ok(())
    }

    fn effective_threshold_ids(&self) -> usize {
        let fair = self
            .consumer
            .as_ref()
            .map_or(u64::MAX, |c| c.fair_budget(64 << 10));
        let bytes = self
            .threshold_bytes
            .min(usize::try_from(fair).unwrap_or(usize::MAX));
        (bytes / std::mem::size_of::<RowId>()).max(1)
    }

    /// Whether no [`RowId`]s have been buffered or spilled.
    pub fn is_empty(&self) -> bool {
        self.mem.is_empty() && self.spilled_count == 0
    }

    /// Appends `ids` to the buffer, spilling to disk when the fair threshold or `TxnSpill` share
    /// is reached. Splits large incoming slices to fit tight `TxnSpill` shares without spurious
    /// OOM.
    pub fn push_slice(&mut self, ids: &[RowId]) -> Result<()> {
        self.check_poisoned()?;
        if ids.is_empty() {
            return Ok(());
        }
        let mut rest = ids;
        while !rest.is_empty() {
            let threshold_ids = self.effective_threshold_ids();
            let mut take = rest.len().min(threshold_ids);
            let projected_bytes =
                self.mem
                    .len()
                    .saturating_add(take)
                    .saturating_mul(std::mem::size_of::<RowId>()) as u64;
            if (self.mem.len().saturating_add(take) >= threshold_ids
                || !self.mem_guard.try_resize(projected_bytes))
                && !self.mem.is_empty()
            {
                self.flush_to_disk()?;
            }
            loop {
                let needed_bytes =
                    self.mem
                        .len()
                        .saturating_add(take)
                        .saturating_mul(std::mem::size_of::<RowId>()) as u64;
                if self.mem_guard.try_resize(needed_bytes) {
                    break;
                }
                if take > 1 {
                    take /= 2;
                    continue;
                }
                let delta = needed_bytes.saturating_sub(self.mem_guard.bytes());
                return Err(self.mem_guard.budget_exceeded_error(delta));
            }
            self.mem.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if self.mem.len() >= threshold_ids || !rest.is_empty() {
                self.flush_to_disk()?;
            }
        }
        Ok(())
    }

    fn flush_to_disk(&mut self) -> Result<()> {
        self.check_poisoned()?;
        if self.mem.is_empty() {
            return Ok(());
        }
        if self.spilled_file.is_none() {
            let writer = match SpillFrameWriter::create(
                self.pool.vfs().as_ref(),
                &self.file_name,
                &TXN_SPILL_MAGIC,
            ) {
                Ok(w) => w,
                Err(e) => {
                    self.poisoned = true;
                    return Err(e);
                }
            };
            self.file_created = true;
            self.spilled_len = writer.written;
            self.spilled_file = Some(writer);
        }
        let mut buf = Vec::with_capacity(self.mem.len() * 8);
        for &id in &self.mem {
            buf.extend_from_slice(&id.sequence.to_le_bytes());
        }
        let drained = self.mem.len() as u64;
        let written = match self
            .spilled_file
            .as_mut()
            .expect("created")
            .write_frame(&buf)
        {
            Ok(n) => n,
            Err(e) => {
                self.poisoned = true;
                return Err(e);
            }
        };
        self.spilled_count += drained;
        self.spilled_len += written;
        self.mem = Vec::new();
        self.mem_guard.clear();
        Ok(())
    }

    /// Streams all buffered/spilled [`RowId`]s in chunks of at most `chunk_size`.
    pub fn for_each_chunk(
        mut self,
        chunk_size: usize,
        mut f: impl FnMut(&[RowId]) -> Result<()>,
    ) -> Result<()> {
        self.check_poisoned()?;
        let chunk_size = chunk_size.max(1);
        // Unregister our `TxnSpill` consumer before streaming into `f` (which typically writes to
        // the owning `Txn`) so we do not halve `Txn`'s `fair_budget` while consuming.
        self.consumer = None;
        if self.spilled_count == 0 {
            let mem = std::mem::take(&mut self.mem);
            self.mem_guard.clear();
            for chunk in mem.chunks(chunk_size) {
                f(chunk)?;
            }
            return Ok(());
        }
        self.flush_to_disk()?;
        // Release the in-memory ID buffer before streaming updates so it does not overlap with
        // the transaction write set.
        self.mem = Vec::new();
        self.mem_guard.clear();
        self.spilled_file.take();
        let total = self.spilled_len;
        {
            let rf = self.pool.get_named(&self.file_name)?;
            check_spill_magic(rf.as_ref(), &self.file_name, &TXN_SPILL_MAGIC)?;
        }
        let mut offset = SPILL_MAGIC_LEN as u64;
        let mut buf = Vec::with_capacity(chunk_size.min(65_536));
        while offset < total {
            let frame = {
                let rf = self.pool.get_named(&self.file_name)?;
                let (frame, next) =
                    read_crc_frame_seq(rf.as_ref(), &self.file_name, offset, total)?;
                offset = next;
                frame
            };
            if !frame.len().is_multiple_of(8) {
                return Err(spill_corrupt(
                    &self.file_name,
                    offset,
                    "ID spill frame length not a multiple of 8",
                ));
            }
            for b in frame.as_chunks::<8>().0 {
                buf.push(RowId::new(u64::from_le_bytes(*b)));
                if buf.len() >= chunk_size {
                    f(&buf)?;
                    buf.clear();
                }
            }
        }
        if !buf.is_empty() {
            f(&buf)?;
        }
        Ok(())
    }
}

/// Bounded-memory buffer of `Vec<Value>` rows that stays in memory up to `fair_budget` (capped by
/// `threshold_bytes`) and spills CRC-32C framed length-prefixed rows to a private `txn-spill-*.tmp`
/// file on the engine's [`rizzdb_log::Vfs`] above it (`ADR-0081`, `ADR-0113`).
pub struct RowSpillBuffer {
    pool: Arc<FilePool>,
    pub(super) file_name: String,
    threshold_bytes: usize,
    mem: Vec<Vec<rizzdb_core::Value>>,
    mem_bytes: usize,
    spilled_file: Option<SpillFrameWriter>,
    file_created: bool,
    poisoned: bool,
    spilled_len: u64,
    first_len: Option<usize>,
    mem_guard: rizzdb_core::MemoryGuard,
    consumer: Option<rizzdb_core::ConsumerGuard>,
}

impl std::fmt::Debug for RowSpillBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RowSpillBuffer")
            .field("mem", &self.mem.len())
            .field("spilled_len", &self.spilled_len)
            .finish()
    }
}

impl Drop for RowSpillBuffer {
    fn drop(&mut self) {
        self.spilled_file.take();
        if self.file_created {
            self.pool.forget_named(&self.file_name);
            let _ = self.pool.vfs().remove(&self.file_name);
        }
    }
}

impl RowSpillBuffer {
    pub(crate) fn new(
        pool: Arc<FilePool>,
        txn_id: TxnId,
        seq: u32,
        threshold_bytes: usize,
        memory: Arc<rizzdb_core::MemoryManager>,
    ) -> Self {
        let consumer = memory.register_consumer(rizzdb_core::MemoryClass::TxnSpill);
        Self {
            pool,
            file_name: spill_filename(txn_id, seq),
            threshold_bytes: threshold_bytes.max(64 * 1024),
            mem: Vec::new(),
            mem_bytes: 0,
            spilled_file: None,
            file_created: false,
            poisoned: false,
            spilled_len: 0,
            first_len: None,
            mem_guard: rizzdb_core::MemoryGuard::empty(memory, rizzdb_core::MemoryClass::TxnSpill),
            consumer: Some(consumer),
        }
    }

    fn check_poisoned(&self) -> Result<()> {
        if self.poisoned {
            return Err(Error::io(
                "write",
                self.file_name.clone(),
                "spill buffer poisoned after an earlier write error",
            ));
        }
        Ok(())
    }

    fn effective_threshold_bytes(&self) -> usize {
        let fair = self
            .consumer
            .as_ref()
            .map_or(u64::MAX, |c| c.fair_budget(64 << 10));
        self.threshold_bytes
            .min(usize::try_from(fair).unwrap_or(usize::MAX))
            .max(1)
    }

    /// Column count of the first row pushed (`None` if empty).
    pub fn first_arity(&self) -> Option<usize> {
        self.first_len
    }

    /// Appends one row to the buffer, spilling to disk when the fair threshold or `TxnSpill` share
    /// is reached.
    pub fn push(&mut self, row: Vec<rizzdb_core::Value>) -> Result<()> {
        self.check_poisoned()?;
        const CHARGE_QUANTUM: usize = 16 * 1024;
        if self.first_len.is_none() {
            self.first_len = Some(row.len());
        }
        let est: usize = row
            .iter()
            .map(rizzdb_core::query_memory::value_bytes)
            .sum::<usize>()
            .saturating_add(24);
        let effective_threshold = self.effective_threshold_bytes();
        let projected = self.mem_bytes.saturating_add(est);
        if projected >= effective_threshold && !self.mem.is_empty() {
            self.flush_to_disk()?;
        }
        let needed = self.mem_bytes.saturating_add(est);
        if needed > self.mem_guard.bytes() as usize {
            let quantum = CHARGE_QUANTUM.min(effective_threshold);
            let rounded = needed.saturating_add(quantum.saturating_sub(1)) / quantum * quantum;
            let desired = rounded.min(effective_threshold.max(needed)) as u64;
            if !self.mem_guard.try_resize(desired) && !self.mem_guard.try_resize(needed as u64) {
                if !self.mem.is_empty() {
                    self.flush_to_disk()?;
                }
                if !self.mem_guard.try_resize(est as u64) {
                    let delta = (est as u64).saturating_sub(self.mem_guard.bytes());
                    return Err(self.mem_guard.budget_exceeded_error(delta));
                }
            }
        }
        self.mem.push(row);
        self.mem_bytes = self.mem_bytes.saturating_add(est);
        if self.mem_bytes >= effective_threshold {
            self.flush_to_disk()?;
        }
        Ok(())
    }

    fn flush_to_disk(&mut self) -> Result<()> {
        self.check_poisoned()?;
        if self.mem.is_empty() {
            return Ok(());
        }
        if self.spilled_file.is_none() {
            let writer = match SpillFrameWriter::create(
                self.pool.vfs().as_ref(),
                &self.file_name,
                &TXN_SPILL_MAGIC,
            ) {
                Ok(w) => w,
                Err(e) => {
                    self.poisoned = true;
                    return Err(e);
                }
            };
            self.file_created = true;
            self.spilled_len = writer.written;
            self.spilled_file = Some(writer);
        }
        let mut w = Writer::with_capacity(self.mem_bytes.min(SPILL_BLOCK_BYTES * 2));
        for vals in &self.mem {
            let row = rizzdb_core::Row::new(vals.clone());
            put_row(&mut w, &row);
        }
        let bytes = w.into_bytes();
        let written = match self
            .spilled_file
            .as_mut()
            .expect("created")
            .write_frame(&bytes)
        {
            Ok(n) => n,
            Err(e) => {
                self.poisoned = true;
                return Err(e);
            }
        };
        self.spilled_len += written;
        self.mem = Vec::new();
        self.mem_bytes = 0;
        self.mem_guard.clear();
        Ok(())
    }

    /// Streams all buffered/spilled rows one by one to `f`.
    pub fn for_each_row(
        mut self,
        mut f: impl FnMut(Vec<rizzdb_core::Value>) -> Result<()>,
    ) -> Result<()> {
        self.check_poisoned()?;
        // Release our `TxnSpill` consumer registration before streaming rows into `f` so we do
        // not contend with the owning `Txn` for `fair_budget`.
        self.consumer = None;
        if self.spilled_len == 0 {
            let mem = std::mem::take(&mut self.mem);
            self.mem_bytes = 0;
            for row in mem {
                let est: usize = row
                    .iter()
                    .map(rizzdb_core::query_memory::value_bytes)
                    .sum::<usize>()
                    .saturating_add(24);
                self.mem_guard.shrink(est as u64);
                f(row)?;
            }
            self.mem_guard.clear();
            return Ok(());
        }
        self.flush_to_disk()?;
        self.mem = Vec::new();
        self.mem_guard.clear();
        self.spilled_file.take();
        let total = self.spilled_len;
        {
            let rf = self.pool.get_named(&self.file_name)?;
            check_spill_magic(rf.as_ref(), &self.file_name, &TXN_SPILL_MAGIC)?;
        }
        let mut offset = SPILL_MAGIC_LEN as u64;
        while offset < total {
            let frame_off = offset;
            let frame = {
                let rf = self.pool.get_named(&self.file_name)?;
                let (frame, next) =
                    read_crc_frame_seq(rf.as_ref(), &self.file_name, offset, total)?;
                offset = next;
                frame
            };
            let mut r = Reader::new(&frame);
            while r.remaining() > 0 {
                let row = get_row(&mut r)
                    .map_err(|reason| spill_corrupt(&self.file_name, frame_off, reason))?;
                f(row.values().to_vec())?;
            }
        }
        Ok(())
    }
}

/// Default write-buffer flush size for [`SpillFile`] (16 KiB).
const QUERY_SPILL_BUF_BYTES: usize = 16 * 1024;

fn query_spill_filename(id: u64, seq: u32) -> String {
    format!("query-spill-{id:016x}-{seq:08x}.tmp")
}

/// Private VFS-backed temporary file of CRC-32C-checked row chunks for query operator spill
/// (`ADR-0080`, `ADR-0011`, `docs/internals/storage-and-wal.md`).
///
/// The backing file is created lazily on the first flushed chunk (so unused partitions create no
/// VFS files) and deleted unconditionally when the [`SpillFile`] is dropped (including on early
/// `LIMIT`, cancellation, or error). Any file left behind by a hard process crash is swept on
/// recovery via `is_query_spill_name`. Any failed write poisons the writer so partially written
/// spill files cannot be finalized or read.
pub struct SpillFile {
    pub(super) pool: Arc<FilePool>,
    file_name: String,
    writer: Option<Box<SpillFrameWriter>>,
    pub(super) buf: Writer,
    buf_rows: u32,
    write_buf_limit: usize,
    total_rows: u64,
    total_bytes: u64,
    seg_start: u64,
    seg_rows: u64,
    file_created: bool,
    poisoned: bool,
}

/// Logical byte range `[start, end)` of one sequential segment inside a shared [`SpillFile`].
///
/// Multiple segments share a single physical VFS file and a single [`FilePool`] slot (`ADR-0106`),
/// allowing multi-column operators such as `WindowSpecStream` to multiplex `1 + K` cursors over
/// `<= 1` OS read descriptor. The owning [`SpillFile`] must outlive any [`SpillReader`] opened
/// from this segment.
#[derive(Clone)]
pub struct SpillSegment {
    pool: Option<Arc<FilePool>>,
    file_name: String,
    start: u64,
    end: u64,
    rows: u64,
}

impl std::fmt::Debug for SpillSegment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpillSegment")
            .field("file_name", &self.file_name)
            .field("start", &self.start)
            .field("end", &self.end)
            .field("rows", &self.rows)
            .finish()
    }
}

impl SpillSegment {
    /// Number of rows stored in this segment.
    #[must_use]
    pub fn row_count(&self) -> u64 {
        self.rows
    }

    /// Whether this segment contains zero rows.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rows == 0
    }

    /// Byte range `[start, end)` within the owning [`SpillFile`].
    #[must_use]
    pub fn byte_range(&self) -> (u64, u64) {
        (self.start, self.end)
    }

    /// Opens a streaming [`SpillReader`] scoped strictly to this segment's `[start, end)` byte
    /// range through the shared [`FilePool`] (`ADR-0106`).
    ///
    /// # Errors
    ///
    /// VFS I/O errors or `StorageCorrupted` if the backing file's magic header is invalid.
    pub fn reader(&self) -> Result<SpillReader> {
        let Some(pool) = &self.pool else {
            return Ok(SpillReader::empty(self.file_name.clone()));
        };
        if self.rows == 0 || self.start >= self.end {
            return Ok(SpillReader::empty(self.file_name.clone()));
        }
        let rf = pool.get_named(&self.file_name)?;
        check_spill_magic(rf.as_ref(), &self.file_name, &QUERY_SPILL_MAGIC)?;
        Ok(SpillReader {
            pool: Some(Arc::clone(pool)),
            file_name: self.file_name.clone(),
            offset: self.start,
            total: self.end,
            chunk_rows: std::collections::VecDeque::new(),
            chunk_held: 0,
        })
    }
}

impl std::fmt::Debug for SpillFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpillFile")
            .field("file_name", &self.file_name)
            .field("total_rows", &self.total_rows)
            .field("total_bytes", &self.total_bytes)
            .finish()
    }
}

impl Drop for SpillFile {
    fn drop(&mut self) {
        self.writer.take();
        if self.file_created {
            self.pool.forget_named(&self.file_name);
            let _ = self.pool.vfs().remove(&self.file_name);
        }
    }
}

impl SpillFile {
    /// Creates a lazy private query spill file backed by a shared [`FilePool`] (`ADR-0106`).
    pub(crate) fn with_pool(pool: Arc<FilePool>, id: u64, seq: u32) -> Self {
        Self {
            pool,
            file_name: query_spill_filename(id, seq),
            writer: None,
            buf: Writer::new(),
            buf_rows: 0,
            write_buf_limit: QUERY_SPILL_BUF_BYTES,
            total_rows: 0,
            total_bytes: 0,
            seg_start: SPILL_MAGIC_LEN as u64,
            seg_rows: 0,
            file_created: false,
            poisoned: false,
        }
    }

    fn check_poisoned(&self) -> Result<()> {
        if self.poisoned {
            return Err(Error::io(
                "write",
                self.file_name.clone(),
                "spill file poisoned after an earlier write error",
            ));
        }
        Ok(())
    }

    /// Creates a lazy private query spill file over `vfs` with a small local [`FilePool`] (tests).
    #[cfg(test)]
    pub(crate) fn new(vfs: Arc<dyn Vfs>, id: u64, seq: u32) -> Self {
        Self::with_pool(Arc::new(FilePool::new(vfs, 16)), id, seq)
    }

    /// Sets the write-buffer flush threshold (clamped to at least 256 bytes).
    #[must_use]
    pub fn with_buffer_limit(mut self, bytes: usize) -> Self {
        self.write_buf_limit = bytes.max(256);
        self
    }

    /// Adjusts the write-buffer flush threshold in place (clamped to at least 256 bytes).
    pub fn set_buffer_limit(&mut self, bytes: usize) {
        self.write_buf_limit = bytes.max(256);
    }

    /// The VFS file name (useful for diagnostics and tests).
    #[must_use]
    pub fn file_name(&self) -> &str {
        &self.file_name
    }

    /// Total rows appended so far.
    #[must_use]
    pub fn row_count(&self) -> u64 {
        self.total_rows
    }

    /// Whether zero rows have been appended.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.total_rows == 0
    }

    /// Total encoded bytes flushed to disk so far.
    #[must_use]
    pub fn bytes_written(&self) -> u64 {
        self.total_bytes
    }

    /// Appends one row of [`rizzdb_core::Value`]s to the spill file, flushing a CRC-checked chunk
    /// whenever the write buffer reaches its threshold.
    ///
    /// # Errors
    ///
    /// VFS I/O errors when flushing to disk.
    pub fn append_row(&mut self, values: &[rizzdb_core::Value]) -> Result<()> {
        self.check_poisoned()?;
        if self.buf_rows == u32::MAX {
            self.flush_chunk()?;
        }
        self.buf.len(values.len());
        for v in values {
            rizzdb_log::codec::put_value(&mut self.buf, v);
        }
        self.buf_rows += 1;
        self.total_rows += 1;
        self.seg_rows += 1;
        if self.buf.as_bytes().len() >= self.write_buf_limit {
            self.flush_chunk()?;
        }
        Ok(())
    }

    /// Flushes any buffered rows of the current logical segment and returns a [`SpillSegment`]
    /// covering `[seg_start, total_bytes)` while keeping the write handle open for subsequent
    /// segments in the same physical VFS file.
    ///
    /// # Errors
    ///
    /// VFS I/O errors when flushing to disk.
    pub fn finish_segment(&mut self) -> Result<SpillSegment> {
        self.check_poisoned()?;
        self.flush_chunk()?;
        if self.seg_rows == 0 {
            return Ok(SpillSegment {
                pool: None,
                file_name: self.file_name.clone(),
                start: self.total_bytes,
                end: self.total_bytes,
                rows: 0,
            });
        }
        let seg = SpillSegment {
            pool: Some(Arc::clone(&self.pool)),
            file_name: self.file_name.clone(),
            start: self.seg_start,
            end: self.total_bytes,
            rows: self.seg_rows,
        };
        self.seg_start = self.total_bytes;
        self.seg_rows = 0;
        Ok(seg)
    }

    fn flush_chunk(&mut self) -> Result<()> {
        self.check_poisoned()?;
        if self.buf_rows == 0 {
            return Ok(());
        }
        let bytes = self.buf.as_bytes();
        if self.writer.is_none() {
            let w = match SpillFrameWriter::create(
                self.pool.vfs().as_ref(),
                &self.file_name,
                &QUERY_SPILL_MAGIC,
            ) {
                Ok(w) => w,
                Err(e) => {
                    self.poisoned = true;
                    return Err(e);
                }
            };
            self.file_created = true;
            self.total_bytes = w.written;
            self.writer = Some(Box::new(w));
            rizzdb_core::profile::count(rizzdb_core::profile::Counter::SpillFiles, 1);
            rizzdb_core::profile::count(
                rizzdb_core::profile::Counter::SpillBytes,
                SPILL_MAGIC_LEN as u64,
            );
        }
        let w = self.writer.as_mut().expect("created above");
        let written = match w.write_query_chunk(bytes, self.buf_rows) {
            Ok(n) => n,
            Err(e) => {
                self.poisoned = true;
                return Err(e);
            }
        };
        let oversized = bytes.len() > self.write_buf_limit.saturating_mul(2);
        self.total_bytes += written;
        rizzdb_core::profile::count(rizzdb_core::profile::Counter::SpillBytes, written);
        if oversized {
            self.buf = Writer::new();
        } else {
            self.buf.clear();
        }
        self.buf_rows = 0;
        Ok(())
    }

    /// Flushes any buffered rows and closes the write handle so readers can stream the file.
    ///
    /// # Errors
    ///
    /// VFS I/O errors when flushing.
    pub fn finish_write(&mut self) -> Result<()> {
        self.check_poisoned()?;
        self.flush_chunk()?;
        self.buf = Writer::new();
        self.writer.take();
        Ok(())
    }

    /// Opens a streaming reader over this spill file (after [`Self::finish_write`]). The caller
    /// must keep `self` alive until the returned [`SpillReader`] is dropped.
    ///
    /// # Errors
    ///
    /// VFS I/O errors when opening the spill file, or `StorageCorrupted` on a corrupt magic header.
    pub fn reader(&self) -> Result<SpillReader> {
        self.check_poisoned()?;
        debug_assert_eq!(
            self.buf_rows, 0,
            "finish_write must be called before reader()"
        );
        if self.total_bytes == 0 {
            return Ok(SpillReader::empty(self.file_name.clone()));
        }
        // Validate availability and magic header through the shared `FilePool` without pinning an
        // owned FD across chunk reads (`ADR-0106`, `docs/internals/storage-and-wal.md`).
        let rf = self.pool.get_named(&self.file_name)?;
        check_spill_magic(rf.as_ref(), &self.file_name, &QUERY_SPILL_MAGIC)?;
        Ok(SpillReader {
            pool: Some(Arc::clone(&self.pool)),
            file_name: self.file_name.clone(),
            offset: SPILL_MAGIC_LEN as u64,
            total: self.total_bytes,
            chunk_rows: std::collections::VecDeque::new(),
            chunk_held: 0,
        })
    }

    /// Finishes writing and consumes this [`SpillFile`] into an [`OwnedSpillReader`] that deletes
    /// the backing VFS file automatically when dropped.
    ///
    /// # Errors
    ///
    /// VFS I/O errors when flushing or opening for read.
    pub fn into_reader(mut self) -> Result<OwnedSpillReader> {
        self.finish_write()?;
        let reader = self.reader()?;
        Ok(OwnedSpillReader {
            reader,
            _file: self,
        })
    }
}

/// Streaming reader over a finalized [`SpillFile`] or [`SpillSegment`], decoding one
/// CRC-32C-checked chunk at a time through the shared [`FilePool`] (`ADR-0106`).
pub struct SpillReader {
    pub(super) pool: Option<Arc<FilePool>>,
    pub(super) file_name: String,
    pub(super) offset: u64,
    pub(super) total: u64,
    pub(super) chunk_rows: std::collections::VecDeque<Vec<rizzdb_core::Value>>,
    pub(super) chunk_held: usize,
}

impl std::fmt::Debug for SpillReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpillReader")
            .field("file_name", &self.file_name)
            .field("offset", &self.offset)
            .field("total", &self.total)
            .finish()
    }
}

impl SpillReader {
    fn empty(file_name: String) -> Self {
        Self {
            pool: None,
            file_name,
            offset: 0,
            total: 0,
            chunk_rows: std::collections::VecDeque::new(),
            chunk_held: 0,
        }
    }

    /// Reads the next row from the spill file, or `Ok(None)` at EOF.
    ///
    /// # Errors
    ///
    /// `StorageCorrupted` on CRC mismatch or truncated chunk, or `Io` on read error.
    pub fn next_row(&mut self) -> Result<Option<Vec<rizzdb_core::Value>>> {
        self.next_row_inner(None)
    }

    /// Returns `true` when the next [`Self::next_row_metered`] call will decode a new chunk from
    /// disk (requiring a fresh chunk reservation) rather than popping a buffered row.
    #[must_use]
    pub fn needs_refill(&self) -> bool {
        self.chunk_rows.is_empty() && self.offset < self.total && self.pool.is_some()
    }

    /// Reads the next row while metering this reader's buffered chunk against `guard`.
    ///
    /// Reserves chunk bytes before reading/decoding each chunk and releases the chunk's
    /// reservation as soon as its rows are drained.
    ///
    /// # Errors
    ///
    /// `MemoryBudgetExceeded`, `StorageCorrupted`, or `Io`.
    pub fn next_row_metered(
        &mut self,
        guard: &mut rizzdb_core::ctx::Reservation<'_>,
    ) -> Result<Option<Vec<rizzdb_core::Value>>> {
        self.next_row_inner(Some(guard))
    }

    fn next_row_inner(
        &mut self,
        mut guard: Option<&mut rizzdb_core::ctx::Reservation<'_>>,
    ) -> Result<Option<Vec<rizzdb_core::Value>>> {
        if let Some(row) = self.chunk_rows.pop_front() {
            if self.chunk_rows.is_empty() && self.chunk_held > 0 {
                if let Some(g) = guard.as_deref_mut() {
                    g.shrink(self.chunk_held);
                }
                self.chunk_held = 0;
            }
            return Ok(Some(row));
        }
        if self.chunk_held > 0 {
            if let Some(g) = guard.as_deref_mut() {
                g.shrink(self.chunk_held);
            }
            self.chunk_held = 0;
        }
        if self.offset >= self.total {
            return Ok(None);
        }
        let Some(pool) = &self.pool else {
            return Ok(None);
        };
        let hdr_off = self.offset;
        if self.total - hdr_off < QUERY_SPILL_CHUNK_HDR as u64 {
            return Err(spill_corrupt(
                &self.file_name,
                hdr_off,
                "truncated spill chunk header",
            ));
        }
        let (payload, payload_off, payload_len, row_count, reserved) = {
            let file = pool.get_named(&self.file_name)?;
            let hdr = file.read_at(hdr_off, QUERY_SPILL_CHUNK_HDR)?;
            if hdr.len() != QUERY_SPILL_CHUNK_HDR {
                return Err(spill_corrupt(
                    &self.file_name,
                    hdr_off,
                    "short read on spill chunk header",
                ));
            }
            let payload_len_u32 = u32::from_le_bytes(hdr[0..4].try_into().expect("4 bytes"));
            let payload_len = payload_len_u32 as usize;
            let expected_crc = u32::from_le_bytes(hdr[4..8].try_into().expect("4 bytes"));
            let row_count_u32 = u32::from_le_bytes(hdr[8..12].try_into().expect("4 bytes"));
            let row_count = row_count_u32 as usize;
            let payload_off = hdr_off + QUERY_SPILL_CHUNK_HDR as u64;
            if (payload_len as u64) > self.total - payload_off {
                return Err(spill_corrupt(
                    &self.file_name,
                    payload_off,
                    "spill chunk payload exceeds file length",
                ));
            }
            // Each encoded row begins with a 4-byte column count, so `row_count` cannot exceed
            // `payload_len / 4`; check before reserving to prevent OOM on corrupted headers.
            if row_count > payload_len / 4 {
                return Err(spill_corrupt(
                    &self.file_name,
                    payload_off,
                    "spill chunk row_count exceeds payload capacity",
                ));
            }
            let mut reserved = 0usize;
            if let Some(g) = guard.as_deref_mut()
                && g.resources().metered()
            {
                let est = payload_len.saturating_add(
                    row_count.saturating_mul(std::mem::size_of::<Vec<rizzdb_core::Value>>()),
                );
                g.grow(est)?;
                reserved = est;
            }
            let payload = match file.read_at(payload_off, payload_len) {
                Ok(p) => p,
                Err(e) => {
                    if reserved > 0
                        && let Some(g) = guard.as_deref_mut()
                    {
                        g.shrink(reserved);
                    }
                    return Err(e);
                }
            };
            if payload.len() != payload_len {
                if reserved > 0
                    && let Some(g) = guard.as_deref_mut()
                {
                    g.shrink(reserved);
                }
                return Err(spill_corrupt(
                    &self.file_name,
                    payload_off,
                    "short read on spill chunk payload",
                ));
            }
            if query_spill_chunk_crc(payload_len_u32, row_count_u32, &payload) != expected_crc {
                if reserved > 0
                    && let Some(g) = guard.as_deref_mut()
                {
                    g.shrink(reserved);
                }
                return Err(spill_corrupt(
                    &self.file_name,
                    payload_off,
                    "spill chunk CRC mismatch",
                ));
            }
            (payload, payload_off, payload_len, row_count, reserved)
        };
        self.offset = payload_off + payload_len as u64;
        let mut r = Reader::new(&payload);
        self.chunk_rows.reserve(row_count.min(payload.len() / 4));
        for _ in 0..row_count {
            let ncols = match r.count(1) {
                Ok(n) => n,
                Err(reason) => {
                    self.chunk_rows.clear();
                    if reserved > 0
                        && let Some(g) = guard.as_deref_mut()
                    {
                        g.shrink(reserved);
                    }
                    return Err(spill_corrupt(&self.file_name, payload_off, reason));
                }
            };
            let mut row = Vec::with_capacity(ncols.min(4096));
            for _ in 0..ncols {
                match rizzdb_log::codec::get_value(&mut r) {
                    Ok(v) => row.push(v),
                    Err(reason) => {
                        self.chunk_rows.clear();
                        if reserved > 0
                            && let Some(g) = guard.as_deref_mut()
                        {
                            g.shrink(reserved);
                        }
                        return Err(spill_corrupt(&self.file_name, payload_off, reason));
                    }
                }
            }
            self.chunk_rows.push_back(row);
        }
        if r.remaining() != 0 {
            self.chunk_rows.clear();
            if reserved > 0
                && let Some(g) = guard.as_deref_mut()
            {
                g.shrink(reserved);
            }
            return Err(spill_corrupt(
                &self.file_name,
                payload_off,
                "trailing bytes in spill chunk",
            ));
        }
        let first = self.chunk_rows.pop_front();
        if self.chunk_rows.is_empty() {
            if reserved > 0
                && let Some(g) = guard
            {
                g.shrink(reserved);
            }
            self.chunk_held = 0;
        } else {
            self.chunk_held = reserved;
        }
        Ok(first)
    }
}

/// Streaming reader that owns its [`SpillFile`] and deletes it automatically when dropped.
#[derive(Debug)]
pub struct OwnedSpillReader {
    reader: SpillReader,
    _file: SpillFile,
}

impl OwnedSpillReader {
    /// Reads the next row from the spill file, or `Ok(None)` at EOF.
    ///
    /// # Errors
    ///
    /// As [`SpillReader::next_row`].
    pub fn next_row(&mut self) -> Result<Option<Vec<rizzdb_core::Value>>> {
        self.reader.next_row()
    }
}
