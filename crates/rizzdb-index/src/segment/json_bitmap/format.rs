//! On-disk `.seg` block format, writer, reader, and streaming k-way merge for JSON bitmaps.

use super::*;

/// One cached decoded data block of a JSON bitmap segment: sorted `(JsonKey, Candidates)` pairs.
pub type JsonBitmapBlock = KeyBitmapBlock<JsonKey>;

impl JsonBitmapBlock {
    /// Computes the decoded heap charge of `entries`.
    pub fn compute_charge(entries: &[(JsonKey, Candidates)]) -> u64 {
        Self::compute_charge_with(entries, JsonKey::heap_bytes)
    }

    /// Returns the contiguous sub-slice of entries belonging to `path`.
    #[inline]
    pub fn entries_for_path(&self, path: &str) -> &[(JsonKey, Candidates)] {
        let start = self
            .entries
            .partition_point(|(k, _)| k.path.as_str() < path);
        let end = start + self.entries[start..].partition_point(|(k, _)| k.path.as_str() == path);
        &self.entries[start..end]
    }
}

/// Directory entry for one data block in a JSON bitmap segment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsonBlockDirEntry {
    /// Byte offset of the block payload in the `.seg` file.
    pub offset: u64,
    /// Byte length of the block payload (excluding trailing 4-byte CRC-32C).
    pub len: u32,
    /// Smallest key in the block.
    pub first_key: JsonKey,
    /// Largest key in the block (`>= first_key`).
    pub last_key: JsonKey,
    /// Bitwise OR of scalar type bits across all scalar entries in this block.
    pub type_mask: u8,
    /// Number of entries in the block (`>= 1`).
    pub entry_count: u32,
    /// Sum of `bm.len()` over all entries in the block.
    pub row_sum: u64,
}

/// Fixed metadata of a JSON bitmap `.seg` file.
#[derive(Clone, Debug)]
pub struct JsonSegmentMeta {
    /// Index identifier.
    pub index: IndexId,
    /// Owning table identifier.
    pub table: TableId,
    /// Indexed JSON column identifier.
    pub column: ColumnId,
    /// `true` for a base segment (`min_ts = 0`, empty `del_blocks`), `false` for a delta segment.
    pub is_base: bool,
    /// Inclusive start of commit timestamp range.
    pub min_ts: Timestamp,
    /// Inclusive end of commit timestamp range.
    pub max_ts: Timestamp,
    /// Minimum MVCC snapshot timestamp whose dirty set is complete in this segment.
    pub lower_ts: Timestamp,
    /// Live row count (base) or delta row-entry count (delta).
    pub row_count: u64,
    /// Distinct path count in `add_blocks`.
    pub path_count: u64,
    /// Distinct scalar value entry count in `add_blocks`.
    pub value_count: u64,
    /// Inserted/live rows covered by this segment.
    pub live_ins: Candidates,
    /// Deleted rows covered by this segment (empty for base).
    pub live_del: Candidates,
    /// Rows with `overflow_any` added in this segment.
    pub overflow_any_add: Candidates,
    /// Rows with `overflow_any` removed in this segment (empty for base).
    pub overflow_any_del: Candidates,
    /// Rows modified at each commit timestamp covered by this segment.
    pub dirty_by_ts: BTreeMap<Timestamp, Candidates>,
    /// Sorted, non-overlapping block directory for `Polarity::Add`.
    pub add_blocks: Vec<JsonBlockDirEntry>,
    /// Sorted, non-overlapping block directory for `Polarity::Del` (empty for base).
    pub del_blocks: Vec<JsonBlockDirEntry>,
}

impl JsonSegmentMeta {
    /// Approximate resident heap memory of this segment's metadata in bytes (`ADR-0088`).
    pub fn memory_bytes(&self) -> u64 {
        let mut bytes = std::mem::size_of::<Self>() as u64
            + self.live_ins.heap_bytes()
            + self.live_del.heap_bytes()
            + self.overflow_any_add.heap_bytes()
            + self.overflow_any_del.heap_bytes();
        for b in self.add_blocks.iter().chain(&self.del_blocks) {
            bytes += std::mem::size_of::<JsonBlockDirEntry>() as u64
                + b.first_key.heap_bytes()
                + b.last_key.heap_bytes();
        }
        for bm in self.dirty_by_ts.values() {
            bytes += 48 + bm.heap_bytes();
        }
        bytes
    }
}

/// Expected identity & metadata cross-checked on [`JsonBitmapSegmentReader::open`].
#[derive(Clone, Copy, Debug)]
pub struct JsonSegmentExpect {
    /// Expected index ID.
    pub index: IndexId,
    /// Expected table ID.
    pub table: TableId,
    /// Expected JSON column ID.
    pub column: ColumnId,
    /// Expected base vs delta role.
    pub is_base: bool,
}

/// Streaming writer for one immutable JSON bitmap `.seg` file (`IndexSegmentFamily::JsonBitmap`).
pub struct JsonBitmapSegmentWriter {
    seg: SegWriter,
    index: IndexId,
    table: TableId,
    column: ColumnId,
    is_base: bool,
    min_ts: Timestamp,
    max_ts: Timestamp,
    lower_ts: Timestamp,
    add_blocks: Vec<JsonBlockDirEntry>,
    del_blocks: Vec<JsonBlockDirEntry>,
    in_del: bool,
    cur_entries: Vec<(JsonKey, Candidates)>,
    cur_bytes: usize,
    cur_type_mask: u8,
    cur_row_sum: u64,
    last_key_written: Option<JsonKey>,
    distinct_paths: u64,
    last_add_path: Option<String>,
    distinct_scalar_values: u64,
}

impl JsonBitmapSegmentWriter {
    /// Creates a new `.seg` file and writes the 8-byte `RZSEG\0\0\x01` header magic.
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        vfs: &dyn Vfs,
        file_id: FileId,
        index: IndexId,
        table: TableId,
        column: ColumnId,
        is_base: bool,
        min_ts: Timestamp,
        max_ts: Timestamp,
        lower_ts: Timestamp,
    ) -> Result<Self> {
        let seg = SegWriter::create(vfs, file_id, true)?;
        Ok(Self {
            seg,
            index,
            table,
            column,
            is_base,
            min_ts,
            max_ts,
            lower_ts,
            add_blocks: Vec::new(),
            del_blocks: Vec::new(),
            in_del: false,
            cur_entries: Vec::new(),
            cur_bytes: 0,
            cur_type_mask: 0,
            cur_row_sum: 0,
            last_key_written: None,
            distinct_paths: 0,
            last_add_path: None,
            distinct_scalar_values: 0,
        })
    }

    /// Switches from writing `Polarity::Add` entries to `Polarity::Del` entries.
    pub fn begin_del_stream(&mut self) -> Result<()> {
        debug_assert!(!self.in_del, "begin_del_stream called twice");
        self.flush_current_block()?;
        self.in_del = true;
        self.last_key_written = None;
        Ok(())
    }

    /// Appends one `(key, bitmap)` entry in strictly ascending `JsonKey` order within the current
    /// stream (`Add` or `Del`). Empty bitmaps are ignored.
    pub fn push(&mut self, key: JsonKey, bm: Candidates) -> Result<()> {
        if bm.is_empty() {
            return Ok(());
        }
        debug_assert!(
            self.last_key_written.as_ref().is_none_or(|p| p < &key),
            "JsonBitmapSegmentWriter keys must be strictly ascending"
        );
        self.last_key_written = Some(key.clone());
        if !self.in_del {
            if self.last_add_path.as_deref() != Some(key.path.as_str()) {
                self.distinct_paths += 1;
                self.last_add_path = Some(key.path.clone());
            }
            if matches!(key.sub, JsonSubKey::Scalar(_)) {
                self.distinct_scalar_values += 1;
            }
        }
        let est = estimate_entry_bytes(&key, &bm);
        if !self.cur_entries.is_empty() && self.cur_bytes + est > TARGET_BLOCK_BYTES {
            self.flush_current_block()?;
        }
        self.cur_type_mask |= key.type_bit();
        self.cur_row_sum = self.cur_row_sum.saturating_add(bm.len());
        self.cur_bytes += est;
        self.cur_entries.push((key, bm));
        if self.cur_bytes >= TARGET_BLOCK_BYTES {
            self.flush_current_block()?;
        }
        Ok(())
    }

    pub(super) fn flush_current_block(&mut self) -> Result<()> {
        if self.cur_entries.is_empty() {
            return Ok(());
        }
        let entries = std::mem::take(&mut self.cur_entries);
        let type_mask = self.cur_type_mask;
        let row_sum = self.cur_row_sum;
        self.cur_bytes = 0;
        self.cur_type_mask = 0;
        self.cur_row_sum = 0;

        let first_key = entries[0].0.clone();
        let last_key = entries[entries.len() - 1].0.clone();
        let (payload, entry_count) =
            encode_key_block_payload(self.seg.name(), &entries, put_json_key)?;
        let (offset, len) = self.seg.write_crc_block(&payload)?;

        let dir_entry = JsonBlockDirEntry {
            offset,
            len,
            first_key,
            last_key,
            type_mask,
            entry_count,
            row_sum,
        };
        if self.in_del {
            self.del_blocks.push(dir_entry);
        } else {
            self.add_blocks.push(dir_entry);
        }
        Ok(())
    }

    /// Writes the CRC-32C metadata section and 48-byte `RZSF` footer, syncs the file, and returns
    /// its manifest [`IndexSegmentRef`].
    #[allow(clippy::too_many_arguments)]
    pub fn finish(
        mut self,
        row_count: u64,
        live_ins: &Candidates,
        live_del: &Candidates,
        overflow_any_add: &Candidates,
        overflow_any_del: &Candidates,
        dirty_by_ts: &BTreeMap<Timestamp, Candidates>,
    ) -> Result<IndexSegmentRef> {
        self.flush_current_block()?;

        let meta_bytes = encode_json_meta(
            self.seg.name(),
            self.index,
            self.table,
            self.column,
            self.is_base,
            self.min_ts,
            self.max_ts,
            self.lower_ts,
            row_count,
            self.distinct_paths,
            self.distinct_scalar_values,
            live_ins,
            live_del,
            overflow_any_add,
            overflow_any_del,
            dirty_by_ts,
            &self.add_blocks,
            &self.del_blocks,
        )?;
        let total_blocks = self.add_blocks.len().saturating_add(self.del_blocks.len());
        let block_count = u32::try_from(total_blocks)
            .map_err(|_| io_err(self.seg.name(), "block count exceeds u32"))?;
        self.seg.finish(
            IndexSegmentFamily::JsonBitmap,
            &meta_bytes,
            self.is_base,
            self.min_ts,
            self.max_ts,
            row_count,
            block_count,
        )
    }
}

/// Block-cached immutable reader for one JSON bitmap `.seg` file (`IndexSegmentFamily::JsonBitmap`).
///
/// Supports deferred file retirement (`ADR-0036`): calling [`Self::defer_retire`] ensures the
/// underlying VFS file handle is closed before the file ID is pushed to [`RetireQueue`] on final
/// `Arc` drop.
pub struct JsonBitmapSegmentReader {
    file: Option<crate::segment::cache::SegmentFile>,
    file_ref: FileRef,
    file_name: String,
    meta: JsonSegmentMeta,
    cache: Arc<dyn SegmentCache>,
    retire_on_drop: std::sync::OnceLock<RetireQueue>,
}

impl std::fmt::Debug for JsonBitmapSegmentReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JsonBitmapSegmentReader")
            .field("file_id", &self.file_ref.id)
            .field("index", &self.meta.index)
            .field("is_base", &self.meta.is_base)
            .field("min_ts", &self.meta.min_ts)
            .field("max_ts", &self.meta.max_ts)
            .finish()
    }
}

impl Drop for JsonBitmapSegmentReader {
    fn drop(&mut self) {
        let mut keys = Vec::with_capacity(self.meta.add_blocks.len() + self.meta.del_blocks.len());
        for b in &self.meta.add_blocks {
            keys.push((b.offset, 0));
        }
        for b in &self.meta.del_blocks {
            keys.push((b.offset, 0));
        }
        if !keys.is_empty() {
            self.cache.evict_file(self.file_ref.id, &keys);
        }
        // Close/forget the VFS read handle BEFORE enqueuing file deletion (`ADR-0036`, `ADR-0106`).
        if let Some(f) = self.file.take() {
            f.close();
        }
        if let Some(retire) = self.retire_on_drop.take() {
            retire.retire(self.file_ref.id, FileKind::IndexSegment);
        }
    }
}

impl JsonBitmapSegmentReader {
    /// Opens and validates a JSON bitmap `.seg` file (reads only the header magic, 48-byte footer,
    /// and metadata section; data blocks are read on demand through `cache`).
    pub fn open(
        vfs: &dyn Vfs,
        seg_ref: &IndexSegmentRef,
        expect: &JsonSegmentExpect,
        cache: Arc<dyn SegmentCache>,
    ) -> Result<Self> {
        Self::open_in(vfs, seg_ref, expect, cache, MemoryClass::Query)
    }

    /// Like [`Self::open`], charging metadata buffers explicitly to `class`.
    pub fn open_in(
        vfs: &dyn Vfs,
        seg_ref: &IndexSegmentRef,
        expect: &JsonSegmentExpect,
        cache: Arc<dyn SegmentCache>,
        class: MemoryClass,
    ) -> Result<Self> {
        let (opened, meta_bytes, _raw_meta_guard) = crate::segment::container::open_segment_in(
            vfs,
            seg_ref,
            IndexSegmentFamily::JsonBitmap,
            cache.as_ref(),
            class,
        )?;
        let memory = cache.memory();
        let meta = decode_json_meta(
            &opened.name,
            &meta_bytes,
            opened.data_start,
            opened.footer.meta_offset,
            expect.index,
            expect.table,
            expect.is_base,
            &memory,
            class,
        )?;

        if meta.column != expect.column {
            return Err(corrupted(&opened.name, "segment column mismatch"));
        }
        let actual_blocks = meta.add_blocks.len() + meta.del_blocks.len();
        verify_seg_ref_matches(
            &opened.name,
            IndexSegmentFamily::JsonBitmap,
            meta.is_base,
            meta.min_ts,
            meta.max_ts,
            meta.row_count,
            seg_ref,
            &opened.footer,
            actual_blocks,
        )?;

        Ok(Self {
            file: Some(opened.file),
            file_ref: opened.file_ref,
            file_name: opened.name,
            meta,
            cache,
            retire_on_drop: std::sync::OnceLock::new(),
        })
    }

    /// Opens without block caching (used for tests or one-shot verification) while still metering
    /// Roaring bitmap decoding against `memory` (`ADR-0113`).
    pub fn open_uncached(
        vfs: &dyn Vfs,
        seg_ref: &IndexSegmentRef,
        expect: &JsonSegmentExpect,
        memory: Arc<MemoryManager>,
    ) -> Result<Self> {
        Self::open(
            vfs,
            seg_ref,
            expect,
            Arc::new(NoopSegmentCache::new(memory)),
        )
    }

    /// Defers physical deletion of this `.seg` file until the last `Arc` drops and closes its VFS
    /// handle (`ADR-0036`).
    pub fn defer_retire(&self, retire: RetireQueue) {
        let _ = self.retire_on_drop.set(retire);
    }

    /// Underlying manifest [`FileId`].
    #[inline]
    pub fn file_id(&self) -> FileId {
        self.file_ref.id
    }

    /// Manifest [`IndexSegmentRef`] for this segment.
    #[inline]
    pub fn segment_ref(&self) -> IndexSegmentRef {
        IndexSegmentRef {
            file: self.file_ref,
            is_base: self.meta.is_base,
            min_ts: self.meta.min_ts,
            max_ts: self.meta.max_ts,
            row_count: self.meta.row_count,
        }
    }

    /// Parsed segment metadata.
    #[inline]
    pub fn meta(&self) -> &JsonSegmentMeta {
        &self.meta
    }

    /// Block directory for `polarity`.
    #[inline]
    pub fn blocks(&self, polarity: Polarity) -> &[JsonBlockDirEntry] {
        match polarity {
            Polarity::Add => &self.meta.add_blocks,
            Polarity::Del => &self.meta.del_blocks,
        }
    }

    /// Streams and CRC-verifies every JSON bitmap block in this segment without populating
    /// `SegmentCache`, returning the verified segment byte length.
    ///
    /// # Errors
    ///
    /// `Error::CheckpointCorrupted` or `Error::Io` on any block checksum or decode failure.
    pub fn verify_all_blocks(&self) -> Result<u64> {
        self.verify_all_blocks_cancellable(&|| Ok(()))
    }

    /// Like [`Self::verify_all_blocks`], polling `check_cancel` before each data block.
    ///
    /// # Errors
    ///
    /// `Error::Cancelled`, `Error::CheckpointCorrupted`, or `Error::Io`.
    pub fn verify_all_blocks_cancellable(
        &self,
        check_cancel: &dyn Fn() -> Result<()>,
    ) -> Result<u64> {
        if self.meta.live_ins.and_len_candidates(&self.meta.live_del) != 0 {
            return Err(corrupted(
                &self.file_name,
                "json bitmap segment live_ins and live_del overlap",
            ));
        }
        if self.meta.is_base && self.meta.row_count != self.meta.live_ins.len() {
            return Err(corrupted(
                &self.file_name,
                format!(
                    "base json bitmap row_count {} differs from live_ins {}",
                    self.meta.row_count,
                    self.meta.live_ins.len()
                ),
            ));
        }
        let mut distinct_paths: u64 = 0;
        let mut last_path: Option<String> = None;
        let mut distinct_scalars: u64 = 0;
        for entry in &self.meta.add_blocks {
            check_cancel()?;
            let blk = self.read_block_uncached_in(entry, MemoryClass::MaintenanceRecovery)?;
            let mut type_mask = 0u8;
            for (key, _) in &blk.entries {
                type_mask |= key.type_bit();
                if last_path.as_deref() != Some(key.path.as_str()) {
                    distinct_paths = distinct_paths.saturating_add(1);
                    last_path = Some(key.path.clone());
                }
                if matches!(key.sub, JsonSubKey::Scalar(_)) {
                    distinct_scalars = distinct_scalars.saturating_add(1);
                }
            }
            if type_mask != entry.type_mask {
                return Err(corrupted(
                    &self.file_name,
                    format!(
                        "json bitmap add block at offset {} type_mask {:#x} != directory {:#x}",
                        entry.offset, type_mask, entry.type_mask
                    ),
                ));
            }
        }
        if distinct_paths != self.meta.path_count {
            return Err(corrupted(
                &self.file_name,
                format!(
                    "json bitmap path_count {} differs from scanned paths {distinct_paths}",
                    self.meta.path_count
                ),
            ));
        }
        if distinct_scalars != self.meta.value_count {
            return Err(corrupted(
                &self.file_name,
                format!(
                    "json bitmap value_count {} differs from scanned scalar values {distinct_scalars}",
                    self.meta.value_count
                ),
            ));
        }
        for entry in &self.meta.del_blocks {
            check_cancel()?;
            let blk = self.read_block_uncached_in(entry, MemoryClass::MaintenanceRecovery)?;
            let type_mask = blk
                .entries
                .iter()
                .fold(0u8, |acc, (k, _)| acc | k.type_bit());
            if type_mask != entry.type_mask {
                return Err(corrupted(
                    &self.file_name,
                    format!(
                        "json bitmap del block at offset {} type_mask {:#x} != directory {:#x}",
                        entry.offset, type_mask, entry.type_mask
                    ),
                ));
            }
        }
        Ok(self.file_ref.len)
    }

    /// Contiguous slice of directory entries whose key range can contain `path`.
    #[inline]
    pub fn blocks_for_path(&self, polarity: Polarity, path: &str) -> &[JsonBlockDirEntry] {
        let dir = self.blocks(polarity);
        let start = dir.partition_point(|b| b.last_key.path.as_str() < path);
        let end = start + dir[start..].partition_point(|b| b.first_key.path.as_str() <= path);
        &dir[start..end]
    }

    /// Accumulates all rows dirty strictly after `read_ts` (`ts > read_ts`) into `out`.
    pub fn accumulate_dirty_after(&self, read_ts: Timestamp, out: &mut Candidates) {
        for (_, bm) in self
            .meta
            .dirty_by_ts
            .range((Bound::Excluded(read_ts), Bound::Unbounded))
        {
            out.or_assign(bm);
        }
    }

    /// Reads and validates one data block through the shared [`SegmentCache`].
    pub fn read_block(&self, entry: &JsonBlockDirEntry) -> Result<Arc<JsonBitmapBlock>> {
        get_or_load_cached(
            &*self.cache,
            self.file_ref.id,
            entry.offset,
            |b: &JsonBitmapBlock| b.charge,
            || self.read_block_uncached(entry),
        )
    }

    /// Reads and validates one data block directly from VFS without touching [`SegmentCache`]
    /// (used by background streaming merges so compaction never pollutes the hot cache).
    pub fn read_block_uncached(&self, entry: &JsonBlockDirEntry) -> Result<JsonBitmapBlock> {
        let file = self
            .file
            .as_ref()
            .expect("reader handle open while referenced");
        read_key_block_uncached(
            file,
            &self.file_name,
            entry.offset,
            entry.len,
            entry.entry_count,
            &entry.first_key,
            &entry.last_key,
            entry.row_sum,
            &self.cache.memory(),
            |r| get_json_key(&self.file_name, r),
            JsonKey::heap_bytes,
        )
    }

    /// Like [`Self::read_block_uncached`], charging raw and decoded buffers explicitly to `class`.
    pub fn read_block_uncached_in(
        &self,
        entry: &JsonBlockDirEntry,
        class: MemoryClass,
    ) -> Result<JsonBitmapBlock> {
        let file = self
            .file
            .as_ref()
            .expect("reader handle open while referenced");
        crate::segment::container::read_key_block_uncached_in(
            file,
            &self.file_name,
            entry.offset,
            entry.len,
            entry.entry_count,
            &entry.first_key,
            &entry.last_key,
            entry.row_sum,
            &self.cache.memory(),
            class,
            |r| get_json_key(&self.file_name, r),
            JsonKey::heap_bytes,
        )
    }

    /// Loads multiple JSON bitmap `.seg` blocks through [`SegmentCache`], batch-reading all
    /// misses in one closure-scoped `IoBatch` over `WorkSlab`s (`ADR-0123`).
    pub fn prefetch_blocks(
        &self,
        entries: &[&JsonBlockDirEntry],
    ) -> Result<Vec<Arc<JsonBitmapBlock>>> {
        let file = self
            .file
            .as_ref()
            .expect("reader handle open while referenced");
        super::super::container::prefetch_key_blocks(
            file,
            &*self.cache,
            self.file_ref.id,
            &self.file_name,
            entries,
            |e| super::super::container::KeyBlockMeta {
                offset: e.offset,
                len: e.len,
                entry_count: e.entry_count,
                first_key: &e.first_key,
                last_key: &e.last_key,
                row_sum: e.row_sum,
            },
            |r| get_json_key(&self.file_name, r),
            JsonKey::heap_bytes,
        )
    }

    /// Point lookup of `key` in `polarity`, fetching at most one block via `BlockCache`.
    pub fn get_key(&self, polarity: Polarity, key: &JsonKey) -> Result<Option<Candidates>> {
        lookup_key_in_dir(
            self.blocks(polarity),
            key,
            |e| &e.first_key,
            |e| &e.last_key,
            |e| self.read_block(e),
        )
    }

    /// Point lookup of `(overflow_key, scalar_key)` for one path, reading a shared data block from
    /// `BlockCache` at most once and batch-reading distinct blocks via `IoBatch`.
    pub fn get_path_overflow_and_key(
        &self,
        polarity: Polarity,
        ov_key: &JsonKey,
        key: &JsonKey,
    ) -> Result<(Option<Candidates>, Option<Candidates>)> {
        let dir = self.blocks(polarity);
        let ov_idx = dir.partition_point(|b| &b.last_key < ov_key);
        let ov_entry = dir.get(ov_idx).filter(|e| ov_key >= &e.first_key);
        let key_idx = dir.partition_point(|b| &b.last_key < key);
        let key_entry = dir.get(key_idx).filter(|e| key >= &e.first_key);
        match (ov_entry, key_entry) {
            (Some(oe), Some(_)) if ov_idx == key_idx => {
                let block = self.read_block(oe)?;
                Ok((block.get(ov_key).cloned(), block.get(key).cloned()))
            }
            (Some(oe), Some(ke)) => {
                let file = self
                    .file
                    .as_ref()
                    .expect("reader handle open while referenced");
                let mut ov = None;
                let mut val = None;
                super::super::container::for_each_key_block(
                    file,
                    &*self.cache,
                    self.file_ref.id,
                    &self.file_name,
                    &[oe, ke],
                    |e| super::super::container::KeyBlockMeta {
                        offset: e.offset,
                        len: e.len,
                        entry_count: e.entry_count,
                        first_key: &e.first_key,
                        last_key: &e.last_key,
                        row_sum: e.row_sum,
                    },
                    |r| get_json_key(&self.file_name, r),
                    JsonKey::heap_bytes,
                    |pos, block| {
                        if pos == 0 {
                            ov = block.get(ov_key).cloned();
                        } else {
                            val = block.get(key).cloned();
                        }
                        Ok(())
                    },
                )?;
                Ok((ov, val))
            }
            (oe, ke) => {
                let ov = match oe {
                    Some(e) => self.read_block(e)?.get(ov_key).cloned(),
                    None => None,
                };
                let val = match ke {
                    Some(e) => self.read_block(e)?.get(key).cloned(),
                    None => None,
                };
                Ok((ov, val))
            }
        }
    }
}

/// Flushes an in-memory [`JsonBitmapDelta`] into an immutable `.seg` file.
#[allow(clippy::too_many_arguments)]
pub fn flush_json_delta_to_segment(
    vfs: &dyn Vfs,
    file_id: FileId,
    index: IndexId,
    table: TableId,
    column: ColumnId,
    delta: &JsonBitmapDelta,
    as_base: bool,
    prev_lower_ts: Timestamp,
    version_horizon: Timestamp,
) -> Result<IndexSegmentRef> {
    let max_ts = delta.max_ts;
    let min_ts = if as_base {
        Timestamp::ZERO
    } else {
        delta.min_ts.min(max_ts)
    };
    let lower_ts = prev_lower_ts.max(version_horizon).min(max_ts);

    let mut w = JsonBitmapSegmentWriter::create(
        vfs, file_id, index, table, column, as_base, min_ts, max_ts, lower_ts,
    )?;

    let live_del_all = Candidates::from_pbitmap(&delta.live_del);
    for (k, bm) in delta.add.iter() {
        let mut c = Candidates::from_pbitmap(bm);
        if !live_del_all.is_empty() {
            c.and_not_assign(&live_del_all);
        }
        if !c.is_empty() {
            w.push(k.clone(), c)?;
        }
    }
    if !as_base {
        w.begin_del_stream()?;
        for (k, bm) in delta.del.iter() {
            let c = Candidates::from_pbitmap(bm);
            if !c.is_empty() {
                w.push(k.clone(), c)?;
            }
        }
    }

    let live_ins = Candidates::from_pbitmap(&delta.live_ins);
    let live_del = if as_base {
        Candidates::new()
    } else {
        live_del_all.clone()
    };
    let mut overflow_any_add = Candidates::from_pbitmap(&delta.overflow_any_add);
    if !live_del_all.is_empty() {
        overflow_any_add.and_not_assign(&live_del_all);
    }
    let overflow_any_del = if as_base {
        Candidates::new()
    } else {
        Candidates::from_pbitmap(&delta.overflow_any_del)
    };
    let mut dirty_by_ts = BTreeMap::new();
    for (&ts, bm) in delta
        .dirty_by_ts
        .range((Bound::Excluded(lower_ts), Bound::Unbounded))
    {
        let c = Candidates::from_pbitmap(bm);
        if !c.is_empty() {
            dirty_by_ts.insert(ts, c);
        }
    }
    let row_count = if as_base {
        live_ins.len()
    } else {
        delta.row_entries.max(live_ins.len() + live_del.len())
    };
    w.finish(
        row_count,
        &live_ins,
        &live_del,
        &overflow_any_add,
        &overflow_any_del,
        &dirty_by_ts,
    )
}

/// Uncached streaming cursor over one polarity stream of one [`JsonBitmapSegmentReader`].
pub(super) struct RawStreamCursor<'a> {
    reader: &'a JsonBitmapSegmentReader,
    dir: &'a [JsonBlockDirEntry],
    next_block: usize,
    entries: std::vec::IntoIter<(JsonKey, Candidates)>,
}

impl<'a> RawStreamCursor<'a> {
    pub(super) fn new(reader: &'a JsonBitmapSegmentReader, polarity: Polarity) -> Self {
        Self {
            reader,
            dir: reader.blocks(polarity),
            next_block: 0,
            entries: Vec::new().into_iter(),
        }
    }

    pub(super) fn next_entry(&mut self) -> Result<Option<(JsonKey, Candidates)>> {
        loop {
            if let Some(item) = self.entries.next() {
                return Ok(Some(item));
            }
            let Some(entry) = self.dir.get(self.next_block) else {
                return Ok(None);
            };
            self.next_block += 1;
            let block = self
                .reader
                .read_block_uncached_in(entry, MemoryClass::MaintenanceRecovery)?;
            self.entries = block.entries.into_iter();
        }
    }
}

pub(super) struct HeapItem {
    key: JsonKey,
    stream_idx: usize,
}

impl PartialEq for HeapItem {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.stream_idx == other.stream_idx
    }
}
impl Eq for HeapItem {}
impl PartialOrd for HeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for HeapItem {
    fn cmp(&self, other: &Self) -> Ordering {
        // Min-heap by `(key, stream_idx)`.
        other
            .key
            .cmp(&self.key)
            .then_with(|| other.stream_idx.cmp(&self.stream_idx))
    }
}

/// Streaming uncached k-way merge of JSON bitmap `.seg` files (`base + deltas` into a new base,
/// or `deltas` into a single delta), pruning settled `dirty_by_ts` entries `<= version_horizon`.
#[allow(clippy::too_many_arguments)]
pub fn merge_json_bitmap_segments(
    vfs: &dyn Vfs,
    file_id: FileId,
    index: IndexId,
    table: TableId,
    column: ColumnId,
    base: Option<&JsonBitmapSegmentReader>,
    deltas: &[Arc<JsonBitmapSegmentReader>],
    into_base: bool,
    version_horizon: Timestamp,
) -> Result<IndexSegmentRef> {
    let mut sources: Vec<&JsonBitmapSegmentReader> = Vec::with_capacity(1 + deltas.len());
    if into_base && let Some(b) = base {
        sources.push(b);
    }
    for d in deltas {
        sources.push(d.as_ref());
    }
    debug_assert!(!sources.is_empty(), "merge requires at least one source");

    let max_ts = sources
        .iter()
        .map(|s| s.meta().max_ts)
        .max()
        .unwrap_or(Timestamp::ZERO);
    let min_ts = if into_base {
        Timestamp::ZERO
    } else {
        sources
            .iter()
            .map(|s| s.meta().min_ts)
            .filter(|&t| t != Timestamp::ZERO)
            .min()
            .unwrap_or(Timestamp::ZERO)
            .min(max_ts)
    };
    let prev_lower = sources
        .iter()
        .map(|s| s.meta().lower_ts)
        .max()
        .unwrap_or(Timestamp::ZERO);
    let lower_ts = prev_lower.max(version_horizon).min(max_ts);

    let mut live_ins = Candidates::new();
    let mut live_del = Candidates::new();
    let mut overflow_any_add = Candidates::new();
    let mut overflow_any_del = Candidates::new();
    let mut dirty_by_ts: BTreeMap<Timestamp, Candidates> = BTreeMap::new();
    let mut delta_row_entries = 0u64;

    for src in &sources {
        let m = src.meta();
        if into_base {
            live_ins.and_not_assign(&m.live_del);
            live_ins.or_assign(&m.live_ins);
            overflow_any_add.and_not_assign(&m.overflow_any_del);
            overflow_any_add.or_assign(&m.overflow_any_add);
            overflow_any_add.and_not_assign(&m.live_del);
        } else {
            // Retain `m.live_del` so row-level tombstones continue masking base segments.
            live_ins.and_not_assign(&m.live_del);
            live_del.or_assign(&m.live_del);

            let cancel_ins = live_del.and(&m.live_ins);
            live_del.and_not_assign(&cancel_ins);
            let rem_ins = m.live_ins.and_not(&cancel_ins);
            live_ins.or_assign(&rem_ins);

            let cancel_od = overflow_any_add.and(&m.overflow_any_del);
            overflow_any_add.and_not_assign(&cancel_od);
            let rem_od = m.overflow_any_del.and_not(&cancel_od);
            overflow_any_del.or_assign(&rem_od);

            let cancel_oa = overflow_any_del.and(&m.overflow_any_add);
            overflow_any_del.and_not_assign(&cancel_oa);
            let rem_oa = m.overflow_any_add.and_not(&cancel_oa);
            overflow_any_add.or_assign(&rem_oa);
            overflow_any_add.and_not_assign(&m.live_del);

            delta_row_entries = delta_row_entries.saturating_add(m.row_count);
        }
        for (&ts, bm) in m
            .dirty_by_ts
            .range((Bound::Excluded(lower_ts), Bound::Unbounded))
        {
            dirty_by_ts.entry(ts).or_default().or_assign(bm);
        }
    }

    let mut w = JsonBitmapSegmentWriter::create(
        vfs, file_id, index, table, column, into_base, min_ts, max_ts, lower_ts,
    )?;

    // Two-pass O(1)-RAM k-way merge (matching `segment/merge.rs`): pass 1 streams `Add` entries
    // and notes whether any non-empty `Del` entries exist; pass 2 (delta-only, when needed)
    // re-streams the sources to emit `Del` entries without buffering them in RAM.
    let mut has_any_del = false;
    stream_merged_json_entries(&sources, into_base, |cur_key, acc_add, acc_del| {
        if !acc_add.is_empty() {
            w.push(cur_key, acc_add)?;
        }
        if !into_base && !acc_del.is_empty() {
            has_any_del = true;
        }
        Ok(())
    })?;

    if !into_base && has_any_del {
        w.begin_del_stream()?;
        stream_merged_json_entries(&sources, into_base, |cur_key, _acc_add, acc_del| {
            if !acc_del.is_empty() {
                w.push(cur_key, acc_del)?;
            }
            Ok(())
        })?;
    }

    let row_count = if into_base {
        live_ins.len()
    } else {
        delta_row_entries.max(live_ins.len() + live_del.len())
    };
    w.finish(
        row_count,
        &live_ins,
        &live_del,
        &overflow_any_add,
        &overflow_any_del,
        &dirty_by_ts,
    )
}

pub(super) fn stream_merged_json_entries(
    sources: &[&JsonBitmapSegmentReader],
    into_base: bool,
    mut emit: impl FnMut(JsonKey, Candidates, Candidates) -> Result<()>,
) -> Result<()> {
    let mut cursors: Vec<RawStreamCursor<'_>> = Vec::with_capacity(sources.len() * 2);
    let mut heads: Vec<Option<(JsonKey, Candidates)>> = Vec::with_capacity(sources.len() * 2);
    let mut heap: BinaryHeap<HeapItem> = BinaryHeap::new();

    for (i, src) in sources.iter().enumerate() {
        let mut c_add = RawStreamCursor::new(src, Polarity::Add);
        let h_add = c_add.next_entry()?;
        if let Some((ref k, _)) = h_add {
            heap.push(HeapItem {
                key: k.clone(),
                stream_idx: 2 * i,
            });
        }
        cursors.push(c_add);
        heads.push(h_add);

        let mut c_del = RawStreamCursor::new(src, Polarity::Del);
        let h_del = c_del.next_entry()?;
        if let Some((ref k, _)) = h_del {
            heap.push(HeapItem {
                key: k.clone(),
                stream_idx: 2 * i + 1,
            });
        }
        cursors.push(c_del);
        heads.push(h_del);
    }

    let mut per_source_add: Vec<Option<Candidates>> = vec![None; sources.len()];
    let mut per_source_del: Vec<Option<Candidates>> = vec![None; sources.len()];

    while let Some(top) = heap.pop() {
        let cur_key = top.key;
        let mut touched_streams = vec![top.stream_idx];
        while let Some(peek) = heap.peek() {
            if peek.key == cur_key {
                touched_streams.push(heap.pop().expect("peeked").stream_idx);
            } else {
                break;
            }
        }
        for s_idx in touched_streams {
            let (_, bm) = heads[s_idx].take().expect("head present");
            let src_i = s_idx / 2;
            if s_idx % 2 == 0 {
                per_source_add[src_i] = Some(bm);
            } else {
                per_source_del[src_i] = Some(bm);
            }
            let next = cursors[s_idx].next_entry()?;
            if let Some((ref nk, _)) = next {
                heap.push(HeapItem {
                    key: nk.clone(),
                    stream_idx: s_idx,
                });
            }
            heads[s_idx] = next;
        }

        let mut acc_add = Candidates::new();
        let mut acc_del = Candidates::new();
        for (src_i, src) in sources.iter().enumerate() {
            if let Some(d) = per_source_del[src_i].take() {
                if into_base {
                    acc_add.and_not_assign(&d);
                } else {
                    let cancel = acc_add.and(&d);
                    acc_add.and_not_assign(&cancel);
                    let rem = d.and_not(&cancel);
                    acc_del.or_assign(&rem);
                }
            }
            if let Some(a) = per_source_add[src_i].take() {
                if into_base {
                    acc_add.or_assign(&a);
                } else {
                    let cancel = acc_del.and(&a);
                    acc_del.and_not_assign(&cancel);
                    let rem = a.and_not(&cancel);
                    acc_add.or_assign(&rem);
                }
            }
            let src_live_del = &src.meta().live_del;
            if !src_live_del.is_empty() {
                acc_add.and_not_assign(src_live_del);
            }
        }

        emit(cur_key, acc_add, acc_del)?;
    }
    Ok(())
}

impl crate::segment::SegmentReader for JsonBitmapSegmentReader {
    #[inline]
    fn reader_info(&self) -> crate::segment::SegmentReaderInfo {
        let m = self.meta();
        crate::segment::SegmentReaderInfo {
            seg_ref: self.segment_ref(),
            lower_ts: m.lower_ts,
            min_ts: m.min_ts,
        }
    }
    fn metadata_bytes(&self) -> u64 {
        self.meta().memory_bytes()
    }
    fn defer_retire(&self, queue: rizzdb_log::checkpoint::RetireQueue) {
        Self::defer_retire(self, queue);
    }
}
