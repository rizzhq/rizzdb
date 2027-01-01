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

/// Exact byte length of the common metadata header encoded by [`put_seg_meta_header`].
pub const SEG_META_HEADER_LEN: usize = 12;

/// Exact byte length of the common timestamp/row-count range encoded by [`put_seg_meta_ts_range`].
pub const SEG_META_TS_RANGE_LEN: usize = 32;

const _: () = assert!(FOOTER_LEN == rizzdb_wire::seg::SEG_FOOTER_LEN);
const _: () = assert!(FOOTER_MAGIC[0] == b'R' && FOOTER_MAGIC[1] == b'Z');
const _: () = assert!(SEG_META_HEADER_LEN == 1 + 1 + 1 + 1 + 4 + 4);
const _: () = assert!(SEG_META_TS_RANGE_LEN == 8 + 8 + 8 + 8);

const WRITE_BUFFER_BYTES: usize = 64 * 1024;

#[inline]
pub(crate) fn io_err(file: &str, msg: &str) -> Error {
    Error::io("write", file.to_owned(), msg.to_owned())
}

#[inline]
pub(crate) fn decode_err<E: std::fmt::Display>(file: &str, e: E) -> Error {
    corrupted(file, e.to_string())
}

/// Builds the canonical 4-byte `.seg` footer flags: `[family_tag, is_base, 0, 0]` (`docs/internals/storage-and-wal.md`).
#[inline]
pub(crate) const fn seg_footer_flags(
    family: rizzdb_log::manifest::IndexSegmentFamily,
    is_base: bool,
) -> [u8; 4] {
    [family.tag(), is_base as u8, 0, 0]
}

/// Buffered sequential writer for an immutable `.seg` container file.
///
/// Mirrors `RunWriter`/`FileWriter`/`BlobWriter`/`WalWriter`: any failed VFS append or sync
/// poisons the writer so no partially-written segment can ever be finalized (`docs/internals/storage-and-wal.md`).
pub(crate) struct SegWriter {
    file: Box<dyn VfsFile>,
    file_id: FileId,
    name: String,
    buf: Box<[u8; WRITE_BUFFER_BYTES]>,
    buf_len: usize,
    written: u64,
    sync_on_finish: bool,
    poisoned: bool,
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
            poisoned: false,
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

    #[inline]
    fn check_poisoned(&self) -> Result<()> {
        if self.poisoned {
            return Err(io_err(
                &self.name,
                "segment writer poisoned after an earlier write error",
            ));
        }
        Ok(())
    }

    fn append_raw(&mut self, data: &[u8]) -> Result<()> {
        if let Err(e) = self.file.append(data) {
            self.poisoned = true;
            return Err(e);
        }
        Ok(())
    }

    /// Appends `data` through the 64 KiB sequential write buffer.
    pub(crate) fn write_bytes(&mut self, data: &[u8]) -> Result<()> {
        self.check_poisoned()?;
        let next_written = self.written.checked_add(data.len() as u64).ok_or_else(|| {
            self.poisoned = true;
            io_err(&self.name, "segment file length overflow")
        })?;
        if self.buf_len + data.len() > WRITE_BUFFER_BYTES {
            self.flush_buf()?;
        }
        if data.len() >= WRITE_BUFFER_BYTES {
            self.append_raw(data)?;
        } else {
            self.buf[self.buf_len..self.buf_len + data.len()].copy_from_slice(data);
            self.buf_len += data.len();
        }
        self.written = next_written;
        Ok(())
    }

    /// Appends `payload` followed by its 4-byte LE CRC-32C and returns `(offset, payload_len)`.
    pub(crate) fn write_crc_block(&mut self, payload: &[u8]) -> Result<(u64, u32)> {
        self.check_poisoned()?;
        let len = u32::try_from(payload.len())
            .map_err(|_| io_err(&self.name, "segment block payload exceeds u32"))?;
        let offset = self.written;
        let crc = crc32c(payload);
        self.write_bytes(payload)?;
        self.write_bytes(&crc.to_le_bytes())?;
        Ok((offset, len))
    }

    fn flush_buf(&mut self) -> Result<()> {
        self.check_poisoned()?;
        if self.buf_len > 0 {
            let n = self.buf_len;
            if let Err(e) = self.file.append(&self.buf[..n]) {
                self.poisoned = true;
                return Err(e);
            }
            self.buf_len = 0;
        }
        Ok(())
    }

    /// Writes `meta_bytes` and the 48-byte `RZSF` trailer, flushes/syncs, and returns the manifest
    /// [`IndexSegmentRef`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn finish(
        mut self,
        family: rizzdb_log::manifest::IndexSegmentFamily,
        meta_bytes: &[u8],
        is_base: bool,
        min_ts: Timestamp,
        max_ts: Timestamp,
        row_count: u64,
        block_count: u32,
    ) -> Result<IndexSegmentRef> {
        self.check_poisoned()?;
        let meta_offset = self.written;
        let meta_len = u32::try_from(meta_bytes.len())
            .map_err(|_| io_err(&self.name, "segment metadata exceeds u32"))?;
        let meta_crc = crc32c(meta_bytes);
        self.write_bytes(meta_bytes)?;

        let footer_flags = seg_footer_flags(family, is_base);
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
        if self.sync_on_finish
            && let Err(e) = self.file.sync()
        {
            self.poisoned = true;
            return Err(e);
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

/// Zero-copy, panic-free `.seg` header, footer, and block-trailer decoders (`ADR-0083`), backed
/// by the pure `#![no_std]` `rizzdb-wire` crate.
pub mod wire {
    use rizzdb_log::crc32c;
    pub use rizzdb_wire::seg::{
        SegBlockTrailerWire, SegFooterWire, SegHeaderWire, decode_seg_header,
    };

    /// Validates a 48-byte `.seg` footer magic and CRC-32C without panicking or allocating.
    #[inline]
    pub fn decode_seg_footer(bytes: &[u8]) -> Result<(&SegFooterWire, u32), &'static str> {
        rizzdb_wire::seg::decode_seg_footer_with_crc(bytes, crc32c)
    }

    /// Splits a `[payload || crc32c]` segment block and validates its 4-byte CRC trailer.
    #[inline]
    pub fn decode_crc_block(raw: &[u8], payload_len: usize) -> Result<&[u8], &'static str> {
        rizzdb_wire::seg::decode_crc_block_with_crc(raw, payload_len, crc32c)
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
/// manifest `footer_crc`, family/base `footer.flags`, and metadata bounds + CRC, returning the
/// pooled [`OpenedSegment`] and validated metadata payload bytes charged to `class`.
pub(crate) fn open_segment_in(
    vfs: &dyn Vfs,
    seg: &IndexSegmentRef,
    expected_family: rizzdb_log::manifest::IndexSegmentFamily,
    cache: &dyn SegmentCache,
    class: MemoryClass,
) -> Result<(OpenedSegment, Vec<u8>, rizzdb_core::MemoryGuard)> {
    let (file, name, data_start, footer, meta_bytes, raw_meta_guard) =
        validate_segment_envelope(vfs, seg, expected_family, &cache.memory(), class)?;
    let seg_file = SegmentFile::from_open(cache, seg.file.id, seg.file.len, file);
    Ok((
        OpenedSegment {
            file: seg_file,
            file_ref: seg.file,
            name,
            data_start,
            footer,
        },
        meta_bytes,
        raw_meta_guard,
    ))
}

#[allow(clippy::type_complexity)]
fn validate_segment_envelope(
    vfs: &dyn Vfs,
    seg: &IndexSegmentRef,
    expected_family: rizzdb_log::manifest::IndexSegmentFamily,
    memory: &std::sync::Arc<MemoryManager>,
    class: MemoryClass,
) -> Result<(
    Box<dyn rizzdb_log::VfsReadFile>,
    String,
    u64,
    SegFooter,
    Vec<u8>,
    rizzdb_core::MemoryGuard,
)> {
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
    wire::decode_seg_header(&header, &expected_magic).map_err(|msg| corrupted(&name, msg))?;

    let footer_offset = actual_len - FOOTER_LEN as u64;
    let footer = file.read_at(footer_offset, FOOTER_LEN)?;
    let (wire_footer, stored_footer_crc) =
        wire::decode_seg_footer(&footer).map_err(|msg| corrupted(&name, msg))?;
    if stored_footer_crc != seg.file.footer_crc {
        return Err(corrupted(
            &name,
            format!(
                "footer CRC {stored_footer_crc:#x} differs from manifest {:#x}",
                seg.file.footer_crc
            ),
        ));
    }

    let meta_offset = wire_footer.meta_offset.get();
    let meta_len = wire_footer.meta_len.get();
    let meta_crc = wire_footer.meta_crc.get();
    let row_count = wire_footer.row_count.get();
    let max_ts = Timestamp::new(wire_footer.max_ts.get());
    let block_count = wire_footer.block_count.get();
    let flags = wire_footer.flags;

    let expected_flags = seg_footer_flags(expected_family, seg.is_base);
    if flags != expected_flags {
        return Err(corrupted(
            &name,
            format!("unexpected segment footer flags {flags:?}, expected {expected_flags:?}"),
        ));
    }
    if row_count != seg.row_count || max_ts != seg.max_ts {
        return Err(corrupted(
            &name,
            "segment footer summary differs from manifest",
        ));
    }

    if meta_offset < magic_len
        || meta_offset
            .checked_add(u64::from(meta_len))
            .is_none_or(|end| end != footer_offset)
    {
        return Err(corrupted(&name, "invalid metadata offset/length in footer"));
    }
    let raw_meta_guard = SegmentFile::reserve_raw_io(memory, class, u64::from(meta_len))?;
    let meta_bytes = file.read_at(meta_offset, meta_len as usize)?;
    if meta_bytes.len() != meta_len as usize || crc32c(&meta_bytes) != meta_crc {
        return Err(corrupted(&name, "metadata CRC mismatch"));
    }

    Ok((
        file,
        name,
        magic_len,
        SegFooter {
            meta_offset,
            row_count,
            max_ts,
            block_count,
            flags,
        },
        meta_bytes,
        raw_meta_guard,
    ))
}

/// Validates a `.seg` file's full container envelope (length, header magic, 48-byte `RZSF`
/// footer, footer CRC, manifest `footer_crc`, family/base `footer.flags`, and metadata bounds +
/// CRC) without decoding family-specific payloads or touching `FilePool` (`ADR-0083`, `docs/internals/storage-and-wal.md`).
///
/// # Errors
///
/// `Error::CheckpointCorrupted` on any envelope or CRC mismatch, `Error::MemoryBudgetExceeded`
/// if metadata exceeds the memory budget, or VFS I/O errors.
pub fn verify_segment_envelope(
    vfs: &dyn Vfs,
    seg: &IndexSegmentRef,
    expected_family: rizzdb_log::manifest::IndexSegmentFamily,
    cache: &dyn SegmentCache,
) -> Result<u64> {
    let _ = validate_segment_envelope(
        vfs,
        seg,
        expected_family,
        &cache.memory(),
        MemoryClass::MaintenanceRecovery,
    )?;
    Ok(seg.file.len)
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
    let class = if memory.share(MemoryClass::Cache) > 0 {
        MemoryClass::Cache
    } else {
        MemoryClass::Query
    };
    read_crc_block_in(file, file_name, offset, len, memory, class)
}

/// Like [`read_crc_block`], charging the raw block read buffer explicitly to `class`.
pub(crate) fn read_crc_block_in(
    file: &SegmentFile,
    file_name: &str,
    offset: u64,
    len: u32,
    memory: &std::sync::Arc<MemoryManager>,
    class: MemoryClass,
) -> Result<super::cache::MeteredBuf> {
    let total = (len as usize)
        .checked_add(4)
        .ok_or_else(|| corrupted(file_name, "block length overflow"))?;
    let mut raw = file.read_at_in(offset, total, memory, class)?;
    let payload_len = len as usize;
    wire::decode_crc_block(&raw, payload_len).map_err(|msg| {
        if msg == "block CRC mismatch" {
            corrupted(file_name, format!("block CRC mismatch at offset {offset}"))
        } else {
            corrupted(file_name, msg)
        }
    })?;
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
            Error::StorageCorrupted(c) => {
                corrupted(file, format!("invalid roaring chunk: {}", c.reason))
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

/// One cached decoded data block of a key-bitmap segment: sorted `(K, Candidates)` pairs.
#[derive(Clone, Debug)]
pub struct KeyBitmapBlock<K> {
    /// Strictly ascending keys with non-empty bitmaps.
    pub entries: Vec<(K, Candidates)>,
    /// Fixed decoded heap charge in bytes for `BlockCache` accounting.
    pub charge: u64,
}

impl<K: Ord> KeyBitmapBlock<K> {
    /// Computes the decoded heap charge of `entries` using `key_heap_bytes` for per-key overhead.
    pub fn compute_charge_with(
        entries: &[(K, Candidates)],
        key_heap_bytes: impl Fn(&K) -> u64,
    ) -> u64 {
        let mut bytes = std::mem::size_of::<Self>() as u64 + (entries.len() as u64) * 64;
        for (k, bm) in entries {
            bytes += key_heap_bytes(k) + bm.heap_bytes();
        }
        bytes.max(64)
    }

    /// Binary-searches this block for `key`.
    #[inline]
    pub fn get(&self, key: &K) -> Option<&Candidates> {
        self.entries
            .binary_search_by(|(k, _)| k.cmp(key))
            .ok()
            .map(|i| &self.entries[i].1)
    }
}

/// Encodes the common metadata header `(version, family_tag, is_base, flags=0, index, table)`.
pub(crate) fn put_seg_meta_header(
    w: &mut Writer,
    version: u8,
    family: rizzdb_log::manifest::IndexSegmentFamily,
    is_base: bool,
    index: rizzdb_core::IndexId,
    table: rizzdb_core::TableId,
) {
    w.u8(version);
    w.u8(family.tag());
    w.u8(u8::from(is_base));
    w.u8(0); // flags
    w.u32(index.get());
    w.u32(table.get());
}

/// Decodes and validates the common metadata header `(version, family, is_base, flags==0, index,
/// table)` against `allowed_versions`, `expected_family`, `expected_is_base`, and expected
/// `(IndexId, TableId)` (`docs/internals/storage-and-wal.md`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn get_seg_meta_header(
    r: &mut Reader<'_>,
    file: &str,
    allowed_versions: &[u8],
    expected_family: rizzdb_log::manifest::IndexSegmentFamily,
    expected_index: rizzdb_core::IndexId,
    expected_table: rizzdb_core::TableId,
    expected_is_base: bool,
) -> Result<(u8, bool, rizzdb_core::IndexId, rizzdb_core::TableId)> {
    let version = r.u8().map_err(|e| decode_err(file, e))?;
    if !allowed_versions.contains(&version) {
        return Err(corrupted(
            file,
            format!("unsupported segment format version {version}"),
        ));
    }
    let family = r.u8().map_err(|e| decode_err(file, e))?;
    if family != expected_family.tag() {
        return Err(corrupted(
            file,
            format!(
                "expected segment family {}, got {family}",
                expected_family.tag()
            ),
        ));
    }
    let is_base = match r.u8().map_err(|e| decode_err(file, e))? {
        0 => false,
        1 => true,
        other => return Err(corrupted(file, format!("invalid is_base flag {other}"))),
    };
    if is_base != expected_is_base {
        return Err(corrupted(
            file,
            format!("segment is_base {is_base} differs from expected {expected_is_base}"),
        ));
    }
    let flags = r.u8().map_err(|e| decode_err(file, e))?;
    if flags != 0 {
        return Err(corrupted(
            file,
            format!("unsupported segment flags {flags}"),
        ));
    }
    let index = rizzdb_core::IndexId::new(r.u32().map_err(|e| decode_err(file, e))?);
    let table = rizzdb_core::TableId::new(r.u32().map_err(|e| decode_err(file, e))?);
    if index != expected_index || table != expected_table {
        return Err(corrupted(
            file,
            format!(
                "index/table ({index:?}, {table:?}) differs from expected ({expected_index:?}, {expected_table:?})"
            ),
        ));
    }
    Ok((version, is_base, index, table))
}

/// Encodes `(min_ts, max_ts, lower_ts, row_count)` in a segment metadata header.
pub(crate) fn put_seg_meta_ts_range(
    w: &mut Writer,
    min_ts: Timestamp,
    max_ts: Timestamp,
    lower_ts: Timestamp,
    row_count: u64,
) {
    w.u64(min_ts.get());
    w.u64(max_ts.get());
    w.u64(lower_ts.get());
    w.u64(row_count);
}

/// Decodes and validates `(min_ts, max_ts, lower_ts, row_count)` (`min_ts <= max_ts` and
/// `lower_ts <= max_ts`).
pub(crate) fn get_seg_meta_ts_range(
    r: &mut Reader<'_>,
    file: &str,
) -> Result<(Timestamp, Timestamp, Timestamp, u64)> {
    let min_ts = Timestamp::new(r.u64().map_err(|e| decode_err(file, e))?);
    let max_ts = Timestamp::new(r.u64().map_err(|e| decode_err(file, e))?);
    let lower_ts = Timestamp::new(r.u64().map_err(|e| decode_err(file, e))?);
    let row_count = r.u64().map_err(|e| decode_err(file, e))?;
    if min_ts > max_ts {
        return Err(corrupted(file, "min_ts > max_ts in segment metadata"));
    }
    if lower_ts > max_ts {
        return Err(corrupted(file, "lower_ts > max_ts in segment metadata"));
    }
    Ok((min_ts, max_ts, lower_ts, row_count))
}

/// Encodes a sorted block directory (`count: u32`, followed by `put_entry` per entry).
pub(crate) fn put_key_block_dir<E>(
    file: &str,
    w: &mut Writer,
    dir: &[E],
    mut put_entry: impl FnMut(&mut Writer, &E),
) -> Result<()> {
    let n =
        u32::try_from(dir.len()).map_err(|_| io_err(file, "block directory length exceeds u32"))?;
    w.u32(n);
    for entry in dir {
        put_entry(w, entry);
    }
    Ok(())
}

/// Cross-checks parsed segment metadata fields against its manifest [`IndexSegmentRef`] and
/// validated [`SegFooter`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn verify_seg_ref_matches(
    file: &str,
    expected_family: rizzdb_log::manifest::IndexSegmentFamily,
    meta_is_base: bool,
    meta_min_ts: Timestamp,
    meta_max_ts: Timestamp,
    meta_row_count: u64,
    seg: &IndexSegmentRef,
    footer: &SegFooter,
    actual_blocks: usize,
) -> Result<()> {
    if meta_is_base != seg.is_base
        || meta_min_ts != seg.min_ts
        || meta_max_ts != seg.max_ts
        || meta_row_count != seg.row_count
        || meta_max_ts != footer.max_ts
        || meta_row_count != footer.row_count
        || footer.flags != seg_footer_flags(expected_family, seg.is_base)
    {
        return Err(corrupted(file, "metadata disagrees with footer/manifest"));
    }
    if actual_blocks != footer.block_count as usize {
        return Err(corrupted(
            file,
            format!(
                "block count {actual_blocks} differs from footer {}",
                footer.block_count
            ),
        ));
    }
    Ok(())
}

/// Looks up a cached decoded segment block at `(file_id, offset, 0)` or loads and inserts it.
pub(crate) fn get_or_load_cached<T: Send + Sync + 'static>(
    cache: &dyn SegmentCache,
    file_id: FileId,
    offset: u64,
    charge_of: impl FnOnce(&T) -> u64,
    load: impl FnOnce() -> Result<T>,
) -> Result<Arc<T>> {
    if let Some(hit) = crate::segment::cache::get_cached::<T>(cache, file_id, offset, 0) {
        return Ok(hit);
    }
    let val = Arc::new(load()?);
    let charge = charge_of(&val);
    crate::segment::cache::insert_cached(cache, file_id, offset, 0, Arc::clone(&val), charge);
    Ok(val)
}

/// CRC-verifies and decodes a `(K, Candidates)` data block directly from a borrowed `[payload || crc32c]`
/// slice (e.g. a [`rizzdb_core::WorkSlab`] slice from `IoBatch`; `ADR-0123`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_crc_key_block_slice<K: Ord>(
    raw: &[u8],
    file_name: &str,
    offset: u64,
    len: u32,
    entry_count: u32,
    first_key: &K,
    last_key: &K,
    row_sum: u64,
    memory: &Arc<MemoryManager>,
    get_key: impl FnMut(&mut Reader<'_>) -> Result<K>,
    key_heap_bytes: impl Fn(&K) -> u64,
) -> Result<KeyBitmapBlock<K>> {
    let payload_len = len as usize;
    let payload = wire::decode_crc_block(raw, payload_len).map_err(|msg| {
        if msg == "block CRC mismatch" {
            corrupted(file_name, format!("block CRC mismatch at offset {offset}"))
        } else {
            corrupted(file_name, msg)
        }
    })?;
    let entries = decode_key_block_entries(
        file_name,
        payload,
        entry_count,
        first_key,
        last_key,
        row_sum,
        memory,
        MemoryClass::Query,
        get_key,
    )?;
    let charge = KeyBitmapBlock::compute_charge_with(&entries, key_heap_bytes);
    Ok(KeyBitmapBlock { entries, charge })
}

/// Directory summary fields for one `(K, Candidates)` data block in a `.seg` file.
pub(crate) struct KeyBlockMeta<'a, K> {
    pub(crate) offset: u64,
    pub(crate) len: u32,
    pub(crate) entry_count: u32,
    pub(crate) first_key: &'a K,
    pub(crate) last_key: &'a K,
    pub(crate) row_sum: u64,
}

/// Streams `(K, Candidates)` blocks through [`SegmentCache`], batch-reading cache misses in one
/// closure-scoped `IoBatch` over pre-reserved `WorkSlab`s (`ADR-0123`) and invoking `visit(pos,
/// block)` as each block completes so uncached callers retain at most one decoded block at a time
/// and can abort/cancel remaining in-flight reads immediately on cancel or budget errors.
#[allow(clippy::too_many_arguments)]
pub(crate) fn for_each_key_block<K: Ord + Send + Sync + 'static, E>(
    file: &SegmentFile,
    cache: &dyn SegmentCache,
    file_id: FileId,
    file_name: &str,
    entries: &[&E],
    meta_of: impl Fn(&E) -> KeyBlockMeta<'_, K>,
    mut get_key: impl FnMut(&mut Reader<'_>) -> Result<K>,
    key_heap_bytes: impl Fn(&K) -> u64,
    mut visit: impl FnMut(usize, Arc<KeyBitmapBlock<K>>) -> Result<()>,
) -> Result<()> {
    let mut misses: Vec<(usize, &E)> = Vec::new();
    for (pos, &entry) in entries.iter().enumerate() {
        let meta = meta_of(entry);
        if let Some(hit) =
            crate::segment::cache::get_cached::<KeyBitmapBlock<K>>(cache, file_id, meta.offset, 0)
        {
            visit(pos, hit)?;
        } else {
            misses.push((pos, entry));
        }
    }
    if misses.is_empty() {
        return Ok(());
    }
    let mut ranges = Vec::with_capacity(misses.len());
    for &(_, entry) in &misses {
        let meta = meta_of(entry);
        let total = (meta.len as usize)
            .checked_add(4)
            .ok_or_else(|| corrupted(file_name, "block length overflow"))?;
        ranges.push((meta.offset, total));
    }
    let memory = cache.memory();
    let mut batch_err: Option<Error> = None;
    file.read_many_into_slabs(&ranges, &memory, |miss_i, res| {
        let (pos, entry) = misses[miss_i];
        let meta = meta_of(entry);
        let raw = match res {
            Ok(bytes) => bytes,
            Err(e) => {
                batch_err = Some(e);
                return std::ops::ControlFlow::Break(());
            }
        };
        match decode_crc_key_block_slice(
            raw,
            file_name,
            meta.offset,
            meta.len,
            meta.entry_count,
            meta.first_key,
            meta.last_key,
            meta.row_sum,
            &memory,
            &mut get_key,
            &key_heap_bytes,
        ) {
            Ok(block) => {
                let charge = block.charge;
                let arc = Arc::new(block);
                crate::segment::cache::insert_cached(
                    cache,
                    file_id,
                    meta.offset,
                    0,
                    Arc::clone(&arc),
                    charge,
                );
                if let Err(e) = visit(pos, arc) {
                    batch_err = Some(e);
                    return std::ops::ControlFlow::Break(());
                }
                std::ops::ControlFlow::Continue(())
            }
            Err(e) => {
                batch_err = Some(e);
                std::ops::ControlFlow::Break(())
            }
        }
    })?;
    if let Some(e) = batch_err {
        return Err(e);
    }
    Ok(())
}

/// Loads multiple `(K, Candidates)` blocks through [`SegmentCache`], batch-reading every cache
/// miss in one closure-scoped `IoBatch` over pre-reserved `WorkSlab`s (`ADR-0123`) while keeping
/// cumulative multi-block heap retention metered by `MemoryManager` (`ADR-0113`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn prefetch_key_blocks<K: Ord + Send + Sync + 'static, E>(
    file: &SegmentFile,
    cache: &dyn SegmentCache,
    file_id: FileId,
    file_name: &str,
    entries: &[&E],
    meta_of: impl Fn(&E) -> KeyBlockMeta<'_, K>,
    get_key: impl FnMut(&mut Reader<'_>) -> Result<K>,
    key_heap_bytes: impl Fn(&K) -> u64,
) -> Result<Vec<Arc<KeyBitmapBlock<K>>>> {
    let mut out: Vec<Option<Arc<KeyBitmapBlock<K>>>> = vec![None; entries.len()];
    let mut retained_guard = rizzdb_core::MemoryGuard::empty(cache.memory(), MemoryClass::Query);
    for_each_key_block(
        file,
        cache,
        file_id,
        file_name,
        entries,
        meta_of,
        get_key,
        key_heap_bytes,
        |pos, arc| {
            if entries.len() > 1 && arc.charge > 0 && !retained_guard.try_grow(arc.charge) {
                return Err(retained_guard.budget_exceeded_error(arc.charge));
            }
            out[pos] = Some(arc);
            Ok(())
        },
    )?;
    Ok(out
        .into_iter()
        .map(|b| b.expect("every segment key block loaded"))
        .collect())
}

/// Reads, CRC-verifies, and decodes a `(K, Candidates)` data block directly from VFS.
#[allow(clippy::too_many_arguments)]
pub(crate) fn read_key_block_uncached<K: Ord>(
    file: &SegmentFile,
    file_name: &str,
    offset: u64,
    len: u32,
    entry_count: u32,
    first_key: &K,
    last_key: &K,
    row_sum: u64,
    memory: &Arc<MemoryManager>,
    get_key: impl FnMut(&mut Reader<'_>) -> Result<K>,
    key_heap_bytes: impl Fn(&K) -> u64,
) -> Result<KeyBitmapBlock<K>> {
    let payload = read_crc_block(file, file_name, offset, len, memory)?;
    let entries = decode_key_block_entries(
        file_name,
        &payload,
        entry_count,
        first_key,
        last_key,
        row_sum,
        memory,
        MemoryClass::Query,
        get_key,
    )?;
    let charge = KeyBitmapBlock::compute_charge_with(&entries, key_heap_bytes);
    Ok(KeyBitmapBlock { entries, charge })
}

/// Like [`read_key_block_uncached`], charging both raw read and decoded entry buffers explicitly
/// to `class`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn read_key_block_uncached_in<K: Ord>(
    file: &SegmentFile,
    file_name: &str,
    offset: u64,
    len: u32,
    entry_count: u32,
    first_key: &K,
    last_key: &K,
    row_sum: u64,
    memory: &Arc<MemoryManager>,
    class: MemoryClass,
    get_key: impl FnMut(&mut Reader<'_>) -> Result<K>,
    key_heap_bytes: impl Fn(&K) -> u64,
) -> Result<KeyBitmapBlock<K>> {
    let payload = read_crc_block_in(file, file_name, offset, len, memory, class)?;
    let entries = decode_key_block_entries(
        file_name,
        &payload,
        entry_count,
        first_key,
        last_key,
        row_sum,
        memory,
        class,
        get_key,
    )?;
    let charge = KeyBitmapBlock::compute_charge_with(&entries, key_heap_bytes);
    Ok(KeyBitmapBlock { entries, charge })
}

/// Point-looks up `key` inside a sorted block directory, fetching at most one block.
pub(crate) fn lookup_key_in_dir<K: Ord, E>(
    dir: &[E],
    key: &K,
    first_key: impl Fn(&E) -> &K,
    last_key: impl Fn(&E) -> &K,
    read_block: impl FnOnce(&E) -> Result<Arc<KeyBitmapBlock<K>>>,
) -> Result<Option<Candidates>> {
    let idx = dir.partition_point(|b| last_key(b) < key);
    let Some(entry) = dir.get(idx) else {
        return Ok(None);
    };
    if key < first_key(entry) {
        return Ok(None);
    }
    let block = read_block(entry)?;
    Ok(block.get(key).cloned())
}

#[cfg(test)]
mod wire_tests {
    use rand::{RngExt, SeedableRng};
    use rand_chacha::ChaCha8Rng;
    use rizzdb_log::files::FileKind;

    use super::wire::{decode_crc_block, decode_seg_footer, decode_seg_header};

    #[test]
    fn zerocopy_seg_decoders_survive_100k_random_buffers() {
        let mut rng = ChaCha8Rng::seed_from_u64(0x8282_0002);
        let expected_magic = FileKind::IndexSegment.magic();
        let mut buf = [0u8; 128];
        for iter in 0..100_000u32 {
            let len = match iter % 4 {
                0 => 8,
                1 => 48,
                2 => (rng.random::<u8>() as usize) % 16,
                _ => (rng.random::<u8>() as usize) % buf.len(),
            };
            let slice = &mut buf[..len];
            for b in slice.iter_mut() {
                *b = rng.random();
            }
            let _ = decode_seg_header(slice, &expected_magic);
            let _ = decode_seg_footer(slice);
            let payload_len = len.saturating_sub(4);
            let _ = decode_crc_block(slice, payload_len);
        }
    }
}
