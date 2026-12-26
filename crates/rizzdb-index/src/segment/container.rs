//! Shared immutable `.seg` container framing, CRC-32C block I/O, and validated/metered
//! [`Candidates`] codecs (`ADR-0083`, `ADR-0106`, `ADR-0113`).
//!
//! All three derived-index segment families (`bitmap`, `json_bitmap`, `fulltext`) share the same
//! physical container layout:
//! ```text
//! [8 B: "RZSEG\0\0\x01"]
//! [data blocks: payload || 4 B LE CRC-32C] ...
//! [metadata section: family-specific bytes]
//! [48 B footer:
//!    0..8   meta_offset: u64 LE
//!    8..12  meta_len: u32 LE
//!    12..16 meta_crc: u32 LE
//!    16..24 row_count: u64 LE
//!    24..32 max_ts: u64 LE
//!    32..36 block_count: u32 LE
//!    36..40 footer_flags: [u8; 4]
//!    40..44 "RZSF"
//!    44..48 footer_crc: u32 LE (CRC-32C over bytes 0..44)]
//! ```
//!
//! Centralizing the container reader/writer, key-block directory codec, and metered Roaring
//! chunk validation ensures every segment family enforces identical bounds, CRC, memory-budget,
//! and `FilePool` invariants with a single source of truth.

use std::collections::BTreeMap;
use std::sync::Arc;

use rizzdb_core::{Error, MemoryClass, MemoryManager, Result, Timestamp};
use rizzdb_log::codec::{Reader, Writer};
use rizzdb_log::files::{FileId, FileKind, FileRef, corrupted, file_name};
use rizzdb_log::manifest::IndexSegmentRef;
use rizzdb_log::{Vfs, VfsFile, crc32c};

use crate::pbitmap::Candidates;
use crate::segment::cache::{SegmentCache, SegmentFile};
use crate::{TrackedRoaring, validate_and_deserialize_roaring_metered};

/// Fixed 48-byte trailer length at the end of every `.seg` file.
pub const FOOTER_LEN: usize = 48;

/// 4-byte footer magic at bytes `40..44` of every `.seg` trailer.
pub const FOOTER_MAGIC: [u8; 4] = *b"RZSF";

const WRITE_BUFFER_BYTES: usize = 64 * 1024;

#[inline]
pub(crate) fn io_err(file: &str, msg: &str) -> Error {
    Error::Io {
        op: "write",
        file: file.to_owned(),
        message: msg.to_owned(),
    }
}

#[inline]
pub(crate) fn decode_err<E: std::fmt::Display>(file: &str, e: E) -> Error {
    corrupted(file, e.to_string())
}

/// Buffered sequential writer for an immutable `.seg` container file.
pub(crate) struct SegWriter {
    file: Box<dyn VfsFile>,
    file_id: FileId,
    name: String,
    buf: Box<[u8; WRITE_BUFFER_BYTES]>,
    buf_len: usize,
    written: u64,
    sync_on_finish: bool,
}

impl SegWriter {
    /// Creates `<file_id>.seg` and writes the 8-byte `RZSEG\0\0\x01` header magic.
    pub(crate) fn create(vfs: &dyn Vfs, file_id: FileId, sync_on_finish: bool) -> Result<Self> {
        let name = file_name(file_id, FileKind::IndexSegment);
        let file = vfs.create(&name)?;
        let mut w = Self {
            file,
            file_id,
            name,
            buf: Box::new([0u8; WRITE_BUFFER_BYTES]),
            buf_len: 0,
            written: 0,
            sync_on_finish,
        };
        w.write_bytes(&FileKind::IndexSegment.magic())?;
        Ok(w)
    }

    #[inline]
    pub(crate) fn set_sync(&mut self, sync: bool) {
        self.sync_on_finish = sync;
    }

    #[inline]
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    #[inline]
    pub(crate) fn written(&self) -> u64 {
        self.written
    }

    /// Appends `data` through the 64 KiB sequential write buffer.
    pub(crate) fn write_bytes(&mut self, data: &[u8]) -> Result<()> {
        if self.buf_len + data.len() > WRITE_BUFFER_BYTES {
            self.flush_buf()?;
        }
        if data.len() >= WRITE_BUFFER_BYTES {
            self.file.append(data)?;
        } else {
            self.buf[self.buf_len..self.buf_len + data.len()].copy_from_slice(data);
            self.buf_len += data.len();
        }
        self.written = self
            .written
            .checked_add(data.len() as u64)
            .ok_or_else(|| io_err(&self.name, "segment file length overflow"))?;
        Ok(())
    }

    /// Appends `payload` followed by its 4-byte LE CRC-32C and returns `(offset, payload_len)`.
    pub(crate) fn write_crc_block(&mut self, payload: &[u8]) -> Result<(u64, u32)> {
        let len = u32::try_from(payload.len())
            .map_err(|_| io_err(&self.name, "segment block payload exceeds u32"))?;
        let offset = self.written;
        let crc = crc32c(payload);
        self.write_bytes(payload)?;
        self.write_bytes(&crc.to_le_bytes())?;
        Ok((offset, len))
    }

    fn flush_buf(&mut self) -> Result<()> {
        if self.buf_len > 0 {
            self.file.append(&self.buf[..self.buf_len])?;
            self.buf_len = 0;
        }
        Ok(())
    }

    /// Writes `meta_bytes` and the 48-byte `RZSF` trailer, flushes/syncs, and returns the manifest
    /// [`IndexSegmentRef`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn finish(
        mut self,
        meta_bytes: &[u8],
        is_base: bool,
        min_ts: Timestamp,
        max_ts: Timestamp,
        row_count: u64,
        block_count: u32,
        footer_flags: [u8; 4],
    ) -> Result<IndexSegmentRef> {
        let meta_offset = self.written;
        let meta_len = u32::try_from(meta_bytes.len())
            .map_err(|_| io_err(&self.name, "segment metadata exceeds u32"))?;
        let meta_crc = crc32c(meta_bytes);
        self.write_bytes(meta_bytes)?;

        let mut footer = [0u8; FOOTER_LEN];
        footer[0..8].copy_from_slice(&meta_offset.to_le_bytes());
        footer[8..12].copy_from_slice(&meta_len.to_le_bytes());
        footer[12..16].copy_from_slice(&meta_crc.to_le_bytes());
        footer[16..24].copy_from_slice(&row_count.to_le_bytes());
        footer[24..32].copy_from_slice(&max_ts.get().to_le_bytes());
        footer[32..36].copy_from_slice(&block_count.to_le_bytes());
        footer[36..40].copy_from_slice(&footer_flags);
        footer[40..44].copy_from_slice(&FOOTER_MAGIC);
        let footer_crc = crc32c(&footer[..44]);
        footer[44..48].copy_from_slice(&footer_crc.to_le_bytes());
        self.write_bytes(&footer)?;

        self.flush_buf()?;
        if self.sync_on_finish {
            self.file.sync()?;
        }

        Ok(IndexSegmentRef {
            file: FileRef {
                id: self.file_id,
                len: self.written,
                footer_crc,
            },
            is_base,
            min_ts,
            max_ts,
            row_count,
        })
    }
}

/// Validated fields decoded from a `.seg` file's 48-byte `RZSF` trailer.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SegFooter {
    pub(crate) meta_offset: u64,
    pub(crate) row_count: u64,
    pub(crate) max_ts: Timestamp,
    pub(crate) block_count: u32,
    pub(crate) flags: [u8; 4],
}

/// Validated `.seg` handle returned by [`open_segment`].
pub(crate) struct OpenedSegment {
    pub(crate) file: SegmentFile,
    pub(crate) file_ref: FileRef,
    pub(crate) name: String,
    pub(crate) data_start: u64,
    pub(crate) footer: SegFooter,
}

/// Opens `<seg.file.id>.seg`, verifies file length, header magic, 48-byte `RZSF` footer + CRC,
/// manifest `footer_crc`, and metadata bounds + CRC, returning the pooled [`OpenedSegment`] and
/// validated metadata payload bytes.
pub(crate) fn open_segment(
    vfs: &dyn Vfs,
    seg: &IndexSegmentRef,
    cache: &dyn SegmentCache,
) -> Result<(OpenedSegment, Vec<u8>, rizzdb_core::MemoryGuard)> {
    let name = file_name(seg.file.id, FileKind::IndexSegment);
    let file = vfs.open_read(&name)?;
    let actual_len = file.len()?;
    let expected_magic = FileKind::IndexSegment.magic();
    let magic_len = expected_magic.len() as u64;
    if actual_len != seg.file.len {
        return Err(corrupted(
            &name,
            format!("length {actual_len} differs from manifest {}", seg.file.len),
        ));
    }
    if actual_len < magic_len + FOOTER_LEN as u64 {
        return Err(corrupted(
            &name,
            format!("truncated file ({actual_len} bytes)"),
        ));
    }
    let header = file.read_at(0, expected_magic.len())?;
    if header.as_slice() != expected_magic {
        return Err(corrupted(&name, "bad header magic"));
    }

    let footer_offset = actual_len - FOOTER_LEN as u64;
    let footer = file.read_at(footer_offset, FOOTER_LEN)?;
    if footer.len() != FOOTER_LEN || footer[40..44] != FOOTER_MAGIC {
        return Err(corrupted(&name, "bad footer magic"));
    }
    let stored_footer_crc = u32::from_le_bytes(footer[44..48].try_into().expect("4 bytes"));
    let calc_footer_crc = crc32c(&footer[..44]);
    if stored_footer_crc != calc_footer_crc {
        return Err(corrupted(&name, "footer CRC mismatch"));
    }
    if stored_footer_crc != seg.file.footer_crc {
        return Err(corrupted(
            &name,
            format!(
                "footer CRC {stored_footer_crc:#x} differs from manifest {:#x}",
                seg.file.footer_crc
            ),
        ));
    }

    let meta_offset = u64::from_le_bytes(footer[0..8].try_into().expect("8 bytes"));
    let meta_len = u32::from_le_bytes(footer[8..12].try_into().expect("4 bytes"));
    let meta_crc = u32::from_le_bytes(footer[12..16].try_into().expect("4 bytes"));
    let row_count = u64::from_le_bytes(footer[16..24].try_into().expect("8 bytes"));
    let max_ts = Timestamp::new(u64::from_le_bytes(
        footer[24..32].try_into().expect("8 bytes"),
    ));
    let block_count = u32::from_le_bytes(footer[32..36].try_into().expect("4 bytes"));
    let flags: [u8; 4] = footer[36..40].try_into().expect("4 bytes");

    if meta_offset < magic_len
        || meta_offset
            .checked_add(u64::from(meta_len))
            .is_none_or(|end| end != footer_offset)
    {
        return Err(corrupted(&name, "invalid metadata offset/length in footer"));
    }
    let raw_meta_guard = cache
        .memory()
        .reserve_hard(MemoryClass::Query, u64::from(meta_len))?;
    let meta_bytes = file.read_at(meta_offset, meta_len as usize)?;
    if meta_bytes.len() != meta_len as usize || crc32c(&meta_bytes) != meta_crc {
        return Err(corrupted(&name, "metadata CRC mismatch"));
    }

    let seg_file = SegmentFile::from_open(cache, seg.file.id, seg.file.len, file);
    Ok((
        OpenedSegment {
            file: seg_file,
            file_ref: seg.file,
            name,
            data_start: magic_len,
            footer: SegFooter {
                meta_offset,
                row_count,
                max_ts,
                block_count,
                flags,
            },
        },
        meta_bytes,
        raw_meta_guard,
    ))
}

/// Reads a `[payload (len bytes) || crc32c (4 bytes)]` block from `file` into a [`MeteredBuf`]
/// governed by `memory` and validates its CRC (`ADR-0113`).
pub(crate) fn read_crc_block(
    file: &SegmentFile,
    file_name: &str,
    offset: u64,
    len: u32,
    memory: &std::sync::Arc<MemoryManager>,
) -> Result<super::cache::MeteredBuf> {
    let total = (len as usize)
        .checked_add(4)
        .ok_or_else(|| corrupted(file_name, "block length overflow"))?;
    let mut raw = file.read_at(offset, total, memory)?;
    if raw.len() != total {
        return Err(corrupted(file_name, "short read on segment block"));
    }
    let payload_len = len as usize;
    let stored_crc = u32::from_le_bytes(raw[payload_len..].try_into().expect("4 bytes"));
    let actual_crc = crc32c(&raw[..payload_len]);
    if stored_crc != actual_crc {
        return Err(corrupted(
            file_name,
            format!("block CRC mismatch at offset {offset}"),
        ));
    }
    raw.truncate(payload_len);
    Ok(raw)
}

/// Validates and decodes one 16-bit chunk of a 64-bit [`Candidates`] bitmap through
/// [`validate_and_deserialize_roaring_metered`] (`ADR-0113`), enforcing:
/// - strictly ascending `hi` keys (`hi > prev_hi`),
/// - non-empty Roaring payload, and
/// - every value strictly `< 2^16` (preventing debug panics or silent `doc_id` corruption in
///   [`Candidates::push_chunk`]).
pub(crate) fn decode_validated_roaring_chunk(
    file: &str,
    bytes: &[u8],
    prev_hi: &mut Option<u64>,
    hi: u64,
    memory: &Arc<MemoryManager>,
    class: MemoryClass,
) -> Result<TrackedRoaring> {
    if let Some(p) = *prev_hi
        && hi <= p
    {
        return Err(corrupted(file, "roaring chunk keys not strictly ascending"));
    }
    *prev_hi = Some(hi);
    let chunk = validate_and_deserialize_roaring_metered(bytes, Arc::clone(memory), class)
        .map_err(|e| match e {
            Error::StorageCorrupted { reason, .. } => {
                corrupted(file, format!("invalid roaring chunk: {reason}"))
            }
            other => other,
        })?;
    if chunk.is_empty() {
        return Err(corrupted(file, "empty roaring chunk in segment"));
    }
    if chunk.max().is_some_and(|m| m >= 1 << 16) {
        return Err(corrupted(file, "roaring chunk has value >= 2^16"));
    }
    Ok(chunk)
}

/// Encodes `bm` in fixed-width framing `(count: u32, [hi: u64, len: u32, roaring_bytes]...)`
/// used by `bitmap` and `json_bitmap` `.seg` files.
pub(crate) fn put_candidates(w: &mut Writer, bm: &Candidates) {
    let count = u32::try_from(bm.chunk_count()).expect("chunk count fits u32");
    w.u32(count);
    let mut scratch = Vec::new();
    for (hi, chunk) in bm.chunks() {
        scratch.clear();
        chunk
            .serialize_into(&mut scratch)
            .expect("Vec<u8> write cannot fail");
        w.u64(hi);
        w.len(scratch.len());
        w.raw(&scratch);
    }
}

/// Decodes `bm` from fixed-width framing via [`decode_validated_roaring_chunk`], absorbing every
/// decoded chunk's [`MemoryGuard`] into `guard` so multi-entry blocks and metadata stay
/// cumulatively bounded by `memory`.
pub(crate) fn get_candidates_guarded(
    r: &mut Reader<'_>,
    file: &str,
    memory: &Arc<MemoryManager>,
    class: MemoryClass,
    guard: &mut rizzdb_core::MemoryGuard,
) -> Result<Candidates> {
    let count = r.u32().map_err(|e| decode_err(file, e))? as usize;
    let mut out = Candidates::new();
    let mut prev_hi: Option<u64> = None;
    for _ in 0..count {
        let hi = r.u64().map_err(|e| decode_err(file, e))?;
        let len = r.u32().map_err(|e| decode_err(file, e))? as usize;
        let bytes = r.bytes(len).map_err(|e| decode_err(file, e))?;
        let chunk = decode_validated_roaring_chunk(file, bytes, &mut prev_hi, hi, memory, class)?;
        let (bm, g) = chunk.into_parts();
        guard.absorb(g);
        out.push_chunk(hi, bm);
    }
    Ok(out)
}

/// Decodes `bm` from fixed-width framing via [`decode_validated_roaring_chunk`], holding all
/// decoded [`TrackedRoaring`] guards concurrently so multi-chunk bitmaps stay bounded by `memory`.
pub(crate) fn get_candidates(
    r: &mut Reader<'_>,
    file: &str,
    memory: &Arc<MemoryManager>,
    class: MemoryClass,
) -> Result<Candidates> {
    let mut guard = rizzdb_core::MemoryGuard::empty(Arc::clone(memory), class);
    get_candidates_guarded(r, file, memory, class, &mut guard)
}

/// Encodes `bm` in varint framing `(count: uvarint, [hi: uvarint64, len: uvarint, roaring_bytes]...)`
/// used by `fulltext` `.seg` files.
pub(crate) fn encode_candidates_varint(bm: &Candidates, out: &mut Vec<u8>) {
    encode_uvarint(
        u32::try_from(bm.chunk_count()).expect("chunk count fits u32"),
        out,
    );
    let mut rbuf = Vec::new();
    for (hi, rb) in bm.chunks() {
        encode_uvarint64(hi, out);
        rbuf.clear();
        rb.serialize_into(&mut rbuf)
            .expect("Vec<u8> write cannot fail");
        encode_uvarint(
            u32::try_from(rbuf.len()).expect("roaring len fits u32"),
            out,
        );
        out.extend_from_slice(&rbuf);
    }
}

/// Decodes `bm` from varint framing via [`decode_validated_roaring_chunk`], absorbing every
/// decoded chunk's [`MemoryGuard`] into `guard` so multi-entry decodes stay cumulatively bounded.
pub(crate) fn decode_candidates_varint_guarded(
    buf: &[u8],
    pos: &mut usize,
    file: &str,
    memory: &Arc<MemoryManager>,
    class: MemoryClass,
    guard: &mut rizzdb_core::MemoryGuard,
) -> Result<Candidates> {
    let n_chunks = decode_uvarint(buf, pos)
        .ok_or_else(|| corrupted(file, "truncated candidates chunk count"))?
        as usize;
    let mut out = Candidates::new();
    let mut prev_hi: Option<u64> = None;
    for _ in 0..n_chunks {
        let hi = decode_uvarint64(buf, pos)
            .ok_or_else(|| corrupted(file, "truncated candidates chunk hi"))?;
        let rlen = decode_uvarint(buf, pos)
            .ok_or_else(|| corrupted(file, "truncated candidates roaring len"))?
            as usize;
        let end_r = pos
            .checked_add(rlen)
            .filter(|&e| e <= buf.len())
            .ok_or_else(|| corrupted(file, "truncated candidates roaring payload"))?;
        let chunk = decode_validated_roaring_chunk(
            file,
            &buf[*pos..end_r],
            &mut prev_hi,
            hi,
            memory,
            class,
        )?;
        *pos = end_r;
        let (bm, g) = chunk.into_parts();
        guard.absorb(g);
        out.push_chunk(hi, bm);
    }
    Ok(out)
}

/// Encodes a `dirty_by_ts` map using fixed-width [`put_candidates`] framing.
pub(crate) fn put_dirty_by_ts(
    file: &str,
    w: &mut Writer,
    dirty_by_ts: &BTreeMap<Timestamp, Candidates>,
) -> Result<()> {
    let dirty_count = u32::try_from(dirty_by_ts.len())
        .map_err(|_| io_err(file, "dirty timestamp count exceeds u32"))?;
    w.u32(dirty_count);
    for (&ts, bm) in dirty_by_ts {
        w.u64(ts.get());
        put_candidates(w, bm);
    }
    Ok(())
}

/// Decodes a `dirty_by_ts` map, enforcing strictly ascending timestamps and absorbing all
/// decoded bitmaps into `guard`.
pub(crate) fn get_dirty_by_ts_guarded(
    r: &mut Reader<'_>,
    file: &str,
    memory: &Arc<MemoryManager>,
    class: MemoryClass,
    reject_empty: bool,
    guard: &mut rizzdb_core::MemoryGuard,
) -> Result<BTreeMap<Timestamp, Candidates>> {
    let dirty_count = r.u32().map_err(|e| decode_err(file, e))? as usize;
    let mut dirty_by_ts = BTreeMap::new();
    let mut prev_ts: Option<Timestamp> = None;
    for _ in 0..dirty_count {
        let ts = Timestamp::new(r.u64().map_err(|e| decode_err(file, e))?);
        if let Some(pt) = prev_ts
            && ts <= pt
        {
            return Err(corrupted(file, "dirty timestamps not strictly ascending"));
        }
        prev_ts = Some(ts);
        let bm = get_candidates_guarded(r, file, memory, class, guard)?;
        if reject_empty && bm.is_empty() {
            return Err(corrupted(file, "empty dirty bitmap in segment metadata"));
        }
        dirty_by_ts.insert(ts, bm);
    }
    Ok(dirty_by_ts)
}

/// Encodes a `(K, Candidates)` data block payload `(count: u32, [key, candidates]...)`.
pub(crate) fn encode_key_block_payload<K>(
    file: &str,
    entries: &[(K, Candidates)],
    mut put_key: impl FnMut(&mut Writer, &K),
) -> Result<(Vec<u8>, u32)> {
    let entry_count =
        u32::try_from(entries.len()).map_err(|_| io_err(file, "block entry count exceeds u32"))?;
    let mut w = Writer::new();
    w.u32(entry_count);
    for (k, bm) in entries {
        put_key(&mut w, k);
        put_candidates(&mut w, bm);
    }
    Ok((w.into_bytes(), entry_count))
}

/// Decodes and validates a `(K, Candidates)` data block payload against its directory summary,
/// holding a cumulative [`MemoryGuard`] across every decoded entry in the block.
#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_key_block_entries<K: Ord>(
    file: &str,
    payload: &[u8],
    expected_count: u32,
    expected_first: &K,
    expected_last: &K,
    expected_row_sum: u64,
    memory: &Arc<MemoryManager>,
    class: MemoryClass,
    mut get_key: impl FnMut(&mut Reader<'_>) -> Result<K>,
) -> Result<Vec<(K, Candidates)>> {
    let mut r = Reader::new(payload);
    let count = r.u32().map_err(|e| decode_err(file, e))?;
    if count != expected_count || count == 0 {
        return Err(corrupted(
            file,
            format!("block entry count {count} differs from directory {expected_count}"),
        ));
    }
    let mut block_guard = rizzdb_core::MemoryGuard::empty(Arc::clone(memory), class);
    let mut entries = Vec::with_capacity((count as usize).min(r.remaining() / 2));
    let mut row_sum = 0u64;
    for i in 0..count {
        let key = get_key(&mut r)?;
        if let Some((prev, _)) = entries.last()
            && &key <= prev
        {
            return Err(corrupted(file, "block keys not strictly ascending"));
        }
        let bm = get_candidates_guarded(&mut r, file, memory, class, &mut block_guard)?;
        if bm.is_empty() {
            return Err(corrupted(file, "empty bitmap entry in block"));
        }
        if i == 0 && &key != expected_first {
            return Err(corrupted(file, "block first key differs from directory"));
        }
        if i + 1 == count && &key != expected_last {
            return Err(corrupted(file, "block last key differs from directory"));
        }
        row_sum = row_sum.saturating_add(bm.len());
        entries.push((key, bm));
    }
    if r.remaining() != 0 {
        return Err(corrupted(file, "trailing bytes in bitmap block"));
    }
    if row_sum != expected_row_sum {
        return Err(corrupted(
            file,
            format!("block row_sum {row_sum} differs from directory {expected_row_sum}"),
        ));
    }
    Ok(entries)
}

/// Validates and decodes a sorted block directory whose entries carry `(offset, len, first_key,
/// last_key, extra, entry_count, row_sum)`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn get_key_block_dir<K: Ord + Clone, E>(
    r: &mut Reader<'_>,
    file: &str,
    data_start: u64,
    data_end: u64,
    guard: &mut rizzdb_core::MemoryGuard,
    mut get_key: impl FnMut(&mut Reader<'_>) -> Result<K>,
    mut build_entry: impl FnMut(&mut Reader<'_>, u64, u32, K, K) -> Result<(u32, E)>,
    mut entry_bytes: impl FnMut(&E) -> u64,
) -> Result<Vec<E>> {
    let n = r.u32().map_err(|e| decode_err(file, e))? as usize;
    let mut dir = Vec::with_capacity(n.min(1024));
    let mut prev_last: Option<K> = None;
    for _ in 0..n {
        let offset = r.u64().map_err(|e| decode_err(file, e))?;
        let len = r.u32().map_err(|e| decode_err(file, e))?;
        let first_key = get_key(r)?;
        let last_key = get_key(r)?;
        if first_key > last_key {
            return Err(corrupted(file, "invalid block directory key range"));
        }
        if let Some(pl) = &prev_last
            && &first_key <= pl
        {
            return Err(corrupted(file, "block directory keys overlap or unsorted"));
        }
        let block_end = offset
            .checked_add(u64::from(len))
            .and_then(|e| e.checked_add(4))
            .ok_or_else(|| corrupted(file, "block offset overflow"))?;
        if offset < data_start || block_end > data_end {
            return Err(corrupted(file, "block out of data section bounds"));
        }
        let next_last = last_key.clone();
        let (entry_count, entry) = build_entry(r, offset, len, first_key, last_key)?;
        if entry_count == 0 {
            return Err(corrupted(file, "invalid block directory entry_count 0"));
        }
        let bytes = entry_bytes(&entry);
        if bytes > 0 && !guard.try_grow(bytes) {
            return Err(guard.budget_exceeded_error(bytes));
        }
        prev_last = Some(next_last);
        dir.push(entry);
    }
    Ok(dir)
}

#[inline]
pub(crate) fn encode_uvarint(mut v: u32, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7F) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline]
pub(crate) fn decode_uvarint(buf: &[u8], pos: &mut usize) -> Option<u32> {
    let mut result: u32 = 0;
    let mut shift: u32 = 0;
    loop {
        let b = *buf.get(*pos)?;
        *pos += 1;
        if shift >= 32 {
            return None;
        }
        let low = u32::from(b & 0x7F);
        if shift == 28 && low > 0x0F {
            return None;
        }
        result |= low << shift;
        if (b & 0x80) == 0 {
            return Some(result);
        }
        shift += 7;
    }
}

#[inline]
pub(crate) fn encode_uvarint64(mut v: u64, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7F) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline]
pub(crate) fn decode_uvarint64(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut result: u64 = 0;
    let mut shift: u32 = 0;
    loop {
        let b = *buf.get(*pos)?;
        *pos += 1;
        if shift >= 64 {
            return None;
        }
        let low = u64::from(b & 0x7F);
        if shift == 63 && low > 1 {
            return None;
        }
        result |= low << shift;
        if (b & 0x80) == 0 {
            return Some(result);
        }
        shift += 7;
    }
}
