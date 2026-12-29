//! Immutable out-of-row blob files (`<id:020>.blb`, `ADR-0089`).
//!
//! Layout:
//! - Common 16-byte header (`RZBLB\0\0\x01` + `FileId` LE).
//! - Sequence of blob records, each starting at `BlobRef::offset`:
//!   - 24-byte header: `BLB1` (4) | `kind_tag u8` | `flags u8` (0) | `reserved u16` (0) |
//!     `payload_len u64` | `payload_crc u32` | `chunk_count u32`.
//!   - `chunk_count` chunks, each: `chunk_len u32` | `chunk_crc u32` | `bytes[chunk_len]`.
//! - 32-byte footer at `len - 32`:
//!   `blob_count u64` | `payload_bytes u64` | `body_crc u32` | `reserved u32` (0) | `RZBF` (4) |
//!   `footer_crc u32`.

use std::sync::Arc;

use rizzdb_core::{BlobKind, BlobReader, BlobRef, Error, Json, MAX_VALUE_BYTES, Result, Value};

use crate::checksum::{crc32c, crc32c_append};
use crate::files::{FileId, FileKind, FileRef, HEADER_LEN, check_header, encode_header, file_name};
use crate::vfs::{Vfs, VfsFile};

/// Maximum bytes per CRC-32C-checked chunk inside a `.blb` record (`1 MiB`).
pub const BLOB_CHUNK_BYTES: usize = 1 << 20;

/// Per-record header magic (`BLB1`).
pub const BLOB_RECORD_MAGIC: [u8; 4] = *b"BLB1";
/// Per-record header byte length.
pub const BLOB_RECORD_HEADER_LEN: usize = 24;
/// Per-chunk framing header length (`chunk_len u32` + `chunk_crc u32`).
pub const BLOB_CHUNK_HEADER_LEN: usize = 8;

/// File footer magic (`RZBF`, `ADR-0053`, `ADR-0089`).
pub const BLOB_FOOTER_MAGIC: [u8; 4] = *b"RZBF";
/// File footer byte length.
pub const BLOB_FOOTER_LEN: usize = 32;

/// Parsed footer of an immutable `.blb` file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlobFooter {
    /// Number of blob records written to the file.
    pub blob_count: u64,
    /// Sum of logical `payload_len` across all records.
    pub payload_bytes: u64,
    /// Rolling CRC-32C over the header and all record headers/chunk CRCs.
    pub body_crc: u32,
    /// CRC-32C over bytes `0..28` of the footer (matches `FileRef::footer_crc`).
    pub footer_crc: u32,
}

impl BlobFooter {
    /// Encodes the 32-byte footer.
    #[must_use]
    pub fn encode(self) -> [u8; BLOB_FOOTER_LEN] {
        let mut out = [0u8; BLOB_FOOTER_LEN];
        out[0..8].copy_from_slice(&self.blob_count.to_le_bytes());
        out[8..16].copy_from_slice(&self.payload_bytes.to_le_bytes());
        out[16..20].copy_from_slice(&self.body_crc.to_le_bytes());
        out[20..24].copy_from_slice(&0u32.to_le_bytes());
        out[24..28].copy_from_slice(&BLOB_FOOTER_MAGIC);
        let crc = crc32c(&out[..28]);
        out[28..32].copy_from_slice(&crc.to_le_bytes());
        out
    }

    /// Decodes and checks a 32-byte footer (`ADR-0124`).
    pub fn decode(bytes: &[u8]) -> std::result::Result<Self, crate::codec::CodecError> {
        use crate::codec::CodecError;
        if bytes.len() != BLOB_FOOTER_LEN {
            return Err(CodecError::Corrupt("blob footer truncated"));
        }
        if bytes[24..28] != BLOB_FOOTER_MAGIC {
            return Err(CodecError::BadMagic {
                what: "blob footer magic mismatch",
            });
        }
        if u32::from_le_bytes(bytes[20..24].try_into().expect("4 bytes")) != 0 {
            return Err(CodecError::Corrupt("blob footer reserved bytes non-zero"));
        }
        let stored_crc = u32::from_le_bytes(bytes[28..32].try_into().expect("4 bytes"));
        let actual_crc = crc32c(&bytes[..28]);
        if stored_crc != actual_crc {
            return Err(CodecError::CrcMismatch {
                what: "blob footer CRC mismatch",
            });
        }
        Ok(Self {
            blob_count: u64::from_le_bytes(bytes[0..8].try_into().expect("8 bytes")),
            payload_bytes: u64::from_le_bytes(bytes[8..16].try_into().expect("8 bytes")),
            body_crc: u32::from_le_bytes(bytes[16..20].try_into().expect("4 bytes")),
            footer_crc: stored_crc,
        })
    }
}

/// Streaming writer for one immutable `<id:020>.blb` file (`ADR-0089`).
pub struct BlobFileWriter {
    id: FileId,
    name: String,
    file: Box<dyn VfsFile>,
    offset: u64,
    blob_count: u64,
    payload_bytes: u64,
    body_crc: u32,
    poisoned: bool,
}

impl BlobFileWriter {
    /// Creates `<id:020>.blb` on `vfs` and writes its 16-byte header.
    ///
    /// # Errors
    ///
    /// VFS create or write errors.
    pub fn create(vfs: &dyn Vfs, id: FileId) -> Result<Self> {
        let name = file_name(id, FileKind::Blob);
        let mut file = vfs.create(&name)?;
        let hdr = encode_header(FileKind::Blob, id);
        file.append(&hdr)?;
        let body_crc = crc32c(&hdr);
        Ok(Self {
            id,
            name,
            file,
            offset: HEADER_LEN as u64,
            blob_count: 0,
            payload_bytes: 0,
            body_crc,
            poisoned: false,
        })
    }

    /// File id of this `.blb` file.
    #[must_use]
    pub const fn id(&self) -> FileId {
        self.id
    }

    /// File name (`<id:020>.blb`).
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Current byte length written before footer.
    #[must_use]
    pub const fn bytes_written(&self) -> u64 {
        self.offset
    }

    /// Number of blob records appended so far.
    #[must_use]
    pub const fn blob_count(&self) -> u64 {
        self.blob_count
    }

    /// Appends one `Text`, `Json`, or `Bytes` payload in 1 MiB CRC-32C-checked chunks and returns
    /// its compact 24-byte [`BlobRef`].
    ///
    /// # Errors
    ///
    /// `Error::TransactionTooLarge` if `bytes.len() > MAX_VALUE_BYTES`, or VFS write errors.
    /// After a VFS write error the writer is poisoned because the file may contain a torn record
    /// whose offset cannot be reused safely (`ADR-0089`).
    pub fn append_blob(&mut self, kind: BlobKind, bytes: &[u8]) -> Result<BlobRef> {
        if self.poisoned {
            return Err(Error::Io {
                op: "append_blob",
                file: self.name.clone(),
                message: "blob writer poisoned after earlier write error".to_owned(),
            });
        }
        if bytes.len() > MAX_VALUE_BYTES {
            return Err(Error::TransactionTooLarge { size: bytes.len() });
        }
        let len_u32 = u32::try_from(bytes.len())
            .map_err(|_| Error::TransactionTooLarge { size: bytes.len() })?;
        let payload_len = bytes.len() as u64;
        let payload_crc = crc32c(bytes);
        let chunk_count = if bytes.is_empty() {
            0u32
        } else {
            u32::try_from(bytes.len().div_ceil(BLOB_CHUNK_BYTES))
                .expect("1 GiB / 1 MiB fits in u32")
        };

        let record_offset = self.offset;
        let mut hdr = [0u8; BLOB_RECORD_HEADER_LEN];
        hdr[0..4].copy_from_slice(&BLOB_RECORD_MAGIC);
        hdr[4] = kind.tag();
        hdr[5] = 0; // flags: raw chunks
        hdr[6..8].copy_from_slice(&0u16.to_le_bytes());
        hdr[8..16].copy_from_slice(&payload_len.to_le_bytes());
        hdr[16..20].copy_from_slice(&payload_crc.to_le_bytes());
        hdr[20..24].copy_from_slice(&chunk_count.to_le_bytes());
        if let Err(e) = self.file.append(&hdr) {
            self.poisoned = true;
            return Err(e);
        }
        self.body_crc = crc32c_append(self.body_crc, &hdr);
        self.offset += BLOB_RECORD_HEADER_LEN as u64;

        for chunk in bytes.chunks(BLOB_CHUNK_BYTES) {
            let clen = u32::try_from(chunk.len()).expect("chunk <= 1 MiB");
            let ccrc = crc32c(chunk);
            let mut chdr = [0u8; BLOB_CHUNK_HEADER_LEN];
            chdr[0..4].copy_from_slice(&clen.to_le_bytes());
            chdr[4..8].copy_from_slice(&ccrc.to_le_bytes());
            if let Err(e) = self.file.append(&chdr) {
                self.poisoned = true;
                return Err(e);
            }
            if let Err(e) = self.file.append(chunk) {
                self.poisoned = true;
                return Err(e);
            }
            self.body_crc = crc32c_append(self.body_crc, &chdr);
            self.offset += (BLOB_CHUNK_HEADER_LEN + chunk.len()) as u64;
        }

        self.blob_count += 1;
        self.payload_bytes += payload_len;
        Ok(BlobRef {
            file_id: self.id.get(),
            offset: record_offset,
            len: len_u32,
            crc: payload_crc,
        })
    }

    /// Writes the 32-byte `RZBF` footer, syncs the file (caller must still `vfs.sync_dir()`), and
    /// returns the finalized [`FileRef`].
    ///
    /// # Errors
    ///
    /// VFS write or sync errors.
    pub fn finish(mut self) -> Result<FileRef> {
        if self.poisoned {
            return Err(Error::Io {
                op: "finish_blob",
                file: self.name.clone(),
                message: "blob writer poisoned after earlier write error".to_owned(),
            });
        }
        let footer = BlobFooter {
            blob_count: self.blob_count,
            payload_bytes: self.payload_bytes,
            body_crc: self.body_crc,
            footer_crc: 0,
        };
        let encoded = footer.encode();
        let footer_crc = u32::from_le_bytes(encoded[28..32].try_into().expect("4 bytes"));
        self.file.append(&encoded)?;
        self.offset += BLOB_FOOTER_LEN as u64;
        self.file.sync()?;
        Ok(FileRef {
            id: self.id,
            len: self.offset,
            footer_crc,
        })
    }
}

fn corrupt(file: &str, offset: u64, reason: impl std::fmt::Display) -> Error {
    Error::CheckpointCorrupted {
        file: file.to_owned(),
        reason: format!("offset {offset}: {reason}"),
    }
}

fn read_exact_at(
    rf: &dyn crate::vfs::VfsReadFile,
    name: &str,
    offset: u64,
    len: usize,
    reason: &str,
) -> Result<Vec<u8>> {
    let bytes = rf.read_at(offset, len)?;
    if bytes.len() != len {
        return Err(corrupt(
            name,
            offset,
            format!("{reason} (short read: got {}, expected {len})", bytes.len()),
        ));
    }
    Ok(bytes)
}

fn read_exact_into(
    rf: &dyn crate::vfs::VfsReadFile,
    name: &str,
    offset: u64,
    dst: &mut [u8],
    reason: &str,
) -> Result<()> {
    let n = rf.read_into(offset, dst)?;
    if n != dst.len() {
        return Err(corrupt(
            name,
            offset,
            format!("{reason} (short read: got {n}, expected {})", dst.len()),
        ));
    }
    Ok(())
}

/// Validates a `.blb` file in O(1) by checking its length, 16-byte header, and 32-byte `RZBF`
/// footer against `expected` (`ADR-0089`). Does not read blob payloads.
///
/// # Errors
///
/// `Error::CheckpointCorrupted` or VFS I/O errors if missing, truncated, or corrupt.
pub fn validate_blob_file(vfs: &dyn Vfs, expected: FileRef) -> Result<BlobFooter> {
    let name = file_name(expected.id, FileKind::Blob);
    let min_len = (HEADER_LEN + BLOB_FOOTER_LEN) as u64;
    if expected.len < min_len {
        return Err(corrupt(&name, 0, "blob file ref shorter than envelope"));
    }
    if !vfs.exists(&name)? {
        return Err(corrupt(&name, 0, "referenced blob file missing"));
    }
    let rf = vfs.open_read(&name)?;
    let actual_len = rf.len()?;
    if actual_len != expected.len {
        return Err(corrupt(
            &name,
            actual_len,
            format!(
                "blob file length {actual_len} does not match manifest {}",
                expected.len
            ),
        ));
    }
    let hdr = read_exact_at(rf.as_ref(), &name, 0, HEADER_LEN, "truncated blob header")?;
    check_header(&hdr, FileKind::Blob, expected.id).map_err(|r| corrupt(&name, 0, r))?;
    let footer_at = expected.len - BLOB_FOOTER_LEN as u64;
    let fbytes = read_exact_at(
        rf.as_ref(),
        &name,
        footer_at,
        BLOB_FOOTER_LEN,
        "truncated blob footer",
    )?;
    let footer = BlobFooter::decode(&fbytes).map_err(|r| corrupt(&name, footer_at, r))?;
    if footer.footer_crc != expected.footer_crc {
        return Err(corrupt(
            &name,
            footer_at,
            "blob footer CRC does not match manifest",
        ));
    }
    Ok(footer)
}

/// Streams and CRC-verifies an entire `.blb` file in bounded memory (`<= 1 MiB` reusable chunk
/// buffer): 16-byte header, every record header and chunk CRC-32C, every record payload CRC,
/// rolling `body_crc`, `blob_count`, `payload_bytes`, and 32-byte `RZBF` footer (`ADR-0089`).
///
/// Returns `(footer, file_len_bytes)`.
///
/// # Errors
///
/// `Error::CheckpointCorrupted` or VFS I/O errors if missing, truncated, or any byte is corrupt.
pub fn verify_blob_file_full(vfs: &dyn Vfs, expected: FileRef) -> Result<(BlobFooter, u64)> {
    verify_blob_file_full_cancellable(vfs, expected, &|| Ok(()))
}

/// Like [`verify_blob_file_full`], polling `check_cancel` before each blob record and chunk so
/// engine close or caller cancellation aborts promptly (`ADR-0101`).
///
/// # Errors
///
/// As [`verify_blob_file_full`], plus any error returned by `check_cancel`.
pub fn verify_blob_file_full_cancellable(
    vfs: &dyn Vfs,
    expected: FileRef,
    check_cancel: &dyn Fn() -> Result<()>,
) -> Result<(BlobFooter, u64)> {
    check_cancel()?;
    let footer = validate_blob_file(vfs, expected)?;
    let name = file_name(expected.id, FileKind::Blob);
    let rf = vfs.open_read(&name)?;
    let hdr = read_exact_at(rf.as_ref(), &name, 0, HEADER_LEN, "truncated blob header")?;
    let mut body_crc = crc32c(&hdr);
    let footer_at = expected.len - BLOB_FOOTER_LEN as u64;
    let mut pos = HEADER_LEN as u64;
    let mut blob_count = 0u64;
    let mut payload_bytes = 0u64;
    let mut chunk_buf: Vec<u8> = Vec::new();

    while pos < footer_at {
        check_cancel()?;
        let rec_end = pos
            .checked_add(BLOB_RECORD_HEADER_LEN as u64)
            .ok_or_else(|| corrupt(&name, pos, "blob record header overflow"))?;
        if rec_end > footer_at {
            return Err(corrupt(&name, pos, "truncated blob record header"));
        }
        let rhdr = read_exact_at(
            rf.as_ref(),
            &name,
            pos,
            BLOB_RECORD_HEADER_LEN,
            "truncated blob record header",
        )?;
        if rhdr[0..4] != BLOB_RECORD_MAGIC {
            return Err(corrupt(&name, pos, "blob record magic mismatch"));
        }
        if BlobKind::from_tag(rhdr[4]).is_none() {
            return Err(corrupt(
                &name,
                pos,
                format!("unknown blob kind {}", rhdr[4]),
            ));
        }
        if rhdr[5] != 0 || rhdr[6] != 0 || rhdr[7] != 0 {
            return Err(corrupt(&name, pos, "non-zero blob record flags/reserved"));
        }
        let payload_len = u64::from_le_bytes(rhdr[8..16].try_into().expect("8 bytes"));
        if payload_len > MAX_VALUE_BYTES as u64 {
            return Err(corrupt(
                &name,
                pos,
                "blob payload_len exceeds MAX_VALUE_BYTES",
            ));
        }
        let expected_payload_crc = u32::from_le_bytes(rhdr[16..20].try_into().expect("4 bytes"));
        let chunk_count = u32::from_le_bytes(rhdr[20..24].try_into().expect("4 bytes"));
        body_crc = crc32c_append(body_crc, &rhdr);
        pos = rec_end;

        let mut running_payload_crc = 0u32;
        let mut read_payload_len = 0u64;
        for _ in 0..chunk_count {
            check_cancel()?;
            let chdr_end = pos
                .checked_add(BLOB_CHUNK_HEADER_LEN as u64)
                .ok_or_else(|| corrupt(&name, pos, "chunk header overflow"))?;
            if chdr_end > footer_at {
                return Err(corrupt(&name, pos, "truncated blob chunk header"));
            }
            let chdr = read_exact_at(
                rf.as_ref(),
                &name,
                pos,
                BLOB_CHUNK_HEADER_LEN,
                "truncated blob chunk header",
            )?;
            let clen = u32::from_le_bytes(chdr[0..4].try_into().expect("4 bytes")) as usize;
            let ccrc = u32::from_le_bytes(chdr[4..8].try_into().expect("4 bytes"));
            if clen == 0 || clen > BLOB_CHUNK_BYTES {
                return Err(corrupt(&name, pos, format!("invalid chunk length {clen}")));
            }
            let data_end = chdr_end
                .checked_add(clen as u64)
                .ok_or_else(|| corrupt(&name, pos, "chunk data overflow"))?;
            if data_end > footer_at {
                return Err(corrupt(&name, pos, "blob chunk exceeds footer offset"));
            }
            chunk_buf.resize(clen, 0);
            read_exact_into(
                rf.as_ref(),
                &name,
                chdr_end,
                &mut chunk_buf,
                "truncated blob chunk payload",
            )?;
            if crc32c(&chunk_buf) != ccrc {
                return Err(corrupt(&name, chdr_end, "blob chunk CRC mismatch"));
            }
            running_payload_crc = crc32c_append(running_payload_crc, &chunk_buf);
            body_crc = crc32c_append(body_crc, &chdr);
            read_payload_len = read_payload_len.saturating_add(clen as u64);
            pos = data_end;
        }

        if read_payload_len != payload_len {
            return Err(corrupt(
                &name,
                pos,
                format!("blob record payload length {read_payload_len} != header {payload_len}"),
            ));
        }
        if running_payload_crc != expected_payload_crc {
            return Err(corrupt(&name, pos, "blob record payload CRC mismatch"));
        }
        blob_count = blob_count.saturating_add(1);
        payload_bytes = payload_bytes.saturating_add(payload_len);
    }

    if pos != footer_at {
        return Err(corrupt(&name, pos, "blob body did not align with footer"));
    }
    if blob_count != footer.blob_count {
        return Err(corrupt(
            &name,
            footer_at,
            format!(
                "blob footer blob_count {} != actual {blob_count}",
                footer.blob_count
            ),
        ));
    }
    if payload_bytes != footer.payload_bytes {
        return Err(corrupt(
            &name,
            footer_at,
            format!(
                "blob footer payload_bytes {} != actual {payload_bytes}",
                footer.payload_bytes
            ),
        ));
    }
    if body_crc != footer.body_crc {
        return Err(corrupt(&name, footer_at, "blob footer body_crc mismatch"));
    }
    Ok((footer, expected.len))
}

/// Validates an on-disk `.blb` file discovered via WAL replay (before manifest registration) and
/// returns its verified [`FileRef`] (`ADR-0089`).
///
/// # Errors
///
/// `Error::CheckpointCorrupted` or VFS I/O errors if missing, truncated, or corrupt.
pub fn validate_blob_file_unreferenced(vfs: &dyn Vfs, id: FileId) -> Result<(FileRef, BlobFooter)> {
    let name = file_name(id, FileKind::Blob);
    let min_len = (HEADER_LEN + BLOB_FOOTER_LEN) as u64;
    if !vfs.exists(&name)? {
        return Err(corrupt(&name, 0, "WAL-referenced blob file missing"));
    }
    let rf = vfs.open_read(&name)?;
    let actual_len = rf.len()?;
    if actual_len < min_len {
        return Err(corrupt(&name, 0, "blob file shorter than envelope"));
    }
    let hdr = read_exact_at(rf.as_ref(), &name, 0, HEADER_LEN, "truncated blob header")?;
    check_header(&hdr, FileKind::Blob, id).map_err(|r| corrupt(&name, 0, r))?;
    let footer_at = actual_len - BLOB_FOOTER_LEN as u64;
    let fbytes = read_exact_at(
        rf.as_ref(),
        &name,
        footer_at,
        BLOB_FOOTER_LEN,
        "truncated blob footer",
    )?;
    let footer = BlobFooter::decode(&fbytes).map_err(|r| corrupt(&name, footer_at, r))?;
    let fref = FileRef {
        id,
        len: actual_len,
        footer_crc: footer.footer_crc,
    };
    Ok((fref, footer))
}

fn read_blob_from_file(
    rf: &dyn crate::vfs::VfsReadFile,
    name: &str,
    kind: BlobKind,
    bref: BlobRef,
    memory: &Arc<rizzdb_core::MemoryManager>,
) -> Result<Value> {
    let file_len = rf.len()?;
    let hdr_end = bref
        .offset
        .checked_add(BLOB_RECORD_HEADER_LEN as u64)
        .ok_or_else(|| corrupt(name, bref.offset, "blob offset overflow"))?;
    if bref.offset < HEADER_LEN as u64 || hdr_end > file_len {
        return Err(corrupt(name, bref.offset, "blob header out of bounds"));
    }
    let hdr = read_exact_at(
        rf,
        name,
        bref.offset,
        BLOB_RECORD_HEADER_LEN,
        "truncated blob record header",
    )?;
    if hdr[0..4] != BLOB_RECORD_MAGIC {
        return Err(corrupt(name, bref.offset, "blob record magic mismatch"));
    }
    let stored_kind = BlobKind::from_tag(hdr[4])
        .ok_or_else(|| corrupt(name, bref.offset, format!("unknown blob kind {}", hdr[4])))?;
    if stored_kind != kind {
        return Err(corrupt(
            name,
            bref.offset,
            format!("blob kind mismatch: expected {kind:?}, found {stored_kind:?}"),
        ));
    }
    if hdr[5] != 0 || hdr[6..8] != [0, 0] {
        return Err(corrupt(name, bref.offset, "unsupported blob flags"));
    }
    let payload_len = u64::from_le_bytes(hdr[8..16].try_into().expect("8 bytes"));
    let payload_crc = u32::from_le_bytes(hdr[16..20].try_into().expect("4 bytes"));
    let chunk_count = u32::from_le_bytes(hdr[20..24].try_into().expect("4 bytes"));
    if payload_len != u64::from(bref.len) || payload_crc != bref.crc {
        return Err(corrupt(
            name,
            bref.offset,
            "blob header does not match BlobRef length/CRC",
        ));
    }

    let min_needed = hdr_end
        .checked_add(u64::from(chunk_count).saturating_mul(BLOB_CHUNK_HEADER_LEN as u64))
        .and_then(|x| x.checked_add(u64::from(bref.len)))
        .ok_or_else(|| corrupt(name, bref.offset, "blob record length overflow"))?;
    if min_needed > file_len {
        return Err(corrupt(
            name,
            bref.offset,
            "blob record exceeds file bounds",
        ));
    }

    let total_len = bref.len as usize;
    let read_chunks_into = |dst: &mut [u8]| -> Result<()> {
        let mut pos = hdr_end;
        let mut written = 0usize;
        let mut running_crc = 0u32;
        for _ in 0..chunk_count {
            let chdr_end = pos
                .checked_add(BLOB_CHUNK_HEADER_LEN as u64)
                .ok_or_else(|| corrupt(name, pos, "chunk header overflow"))?;
            if chdr_end > file_len {
                return Err(corrupt(name, pos, "blob chunk header truncated"));
            }
            let chdr = read_exact_at(
                rf,
                name,
                pos,
                BLOB_CHUNK_HEADER_LEN,
                "truncated blob chunk header",
            )?;
            let clen = u32::from_le_bytes(chdr[0..4].try_into().expect("4 bytes")) as usize;
            let ccrc = u32::from_le_bytes(chdr[4..8].try_into().expect("4 bytes"));
            if clen == 0 || clen > BLOB_CHUNK_BYTES {
                return Err(corrupt(name, pos, format!("invalid chunk length {clen}")));
            }
            let data_end = chdr_end
                .checked_add(clen as u64)
                .ok_or_else(|| corrupt(name, pos, "chunk data overflow"))?;
            if data_end > file_len || written.saturating_add(clen) > total_len {
                return Err(corrupt(name, pos, "blob chunk exceeds payload bounds"));
            }
            let slice = &mut dst[written..written + clen];
            read_exact_into(rf, name, chdr_end, slice, "truncated blob chunk payload")?;
            if crc32c(slice) != ccrc {
                return Err(corrupt(name, chdr_end, "blob chunk CRC mismatch"));
            }
            running_crc = crc32c_append(running_crc, slice);
            written += clen;
            pos = data_end;
        }
        if written != total_len {
            return Err(corrupt(
                name,
                bref.offset,
                "blob chunk total length mismatch",
            ));
        }
        if running_crc != bref.crc {
            return Err(corrupt(name, bref.offset, "blob payload CRC mismatch"));
        }
        Ok(())
    };

    // `Bytes` and `Array` own an `Arc<[u8]>`, so reading chunks directly into one pre-reserved
    // `Arc<[u8]>` avoids a second copy (`1x` peak heap instead of `2x`; `ADR-0113`).
    if matches!(kind, BlobKind::Bytes | BlobKind::Array) {
        let _guard = memory.reserve_hard(rizzdb_core::MemoryClass::Query, u64::from(bref.len))?;
        let mut arc: Arc<[u8]> = std::iter::repeat_n(0u8, total_len).collect();
        let slice = Arc::get_mut(&mut arc).expect("freshly allocated Arc has unique ownership");
        read_chunks_into(slice)?;
        return match kind {
            BlobKind::Bytes => Ok(Value::Bytes(arc)),
            BlobKind::Array => {
                let arr = rizzdb_core::ArrayVal::from_bytes(arc)
                    .map_err(|e| corrupt(name, bref.offset, format!("invalid Array blob: {e}")))?;
                Ok(Value::Array(arr))
            }
            BlobKind::Text | BlobKind::Json => unreachable!(),
        };
    }

    let mut out = rizzdb_core::TrackedBuf::try_with_capacity(
        total_len,
        Arc::clone(memory),
        rizzdb_core::MemoryClass::Query,
    )?;
    out.try_resize(total_len, 0)?;
    read_chunks_into(out.as_mut_slice())?;

    // Safe Rust cannot construct `Arc<str>` in-place from a mutable byte buffer, so `Text` and
    // `Json` transiently overlap `out` and the returned `Arc<str>` (`2 * bref.len` peak heap);
    // meter the overlap explicitly (`ADR-0113`).
    let _copy_guard = memory.reserve_hard(rizzdb_core::MemoryClass::Query, u64::from(bref.len))?;
    match kind {
        BlobKind::Text => {
            let s = std::str::from_utf8(out.as_slice())
                .map_err(|_| corrupt(name, bref.offset, "invalid UTF-8 in text blob"))?;
            Ok(Value::Text(Arc::from(s)))
        }
        BlobKind::Json => {
            let s = std::str::from_utf8(out.as_slice())
                .map_err(|_| corrupt(name, bref.offset, "invalid UTF-8 in JSON blob"))?;
            let j = Json::parse(s)
                .map_err(|e| corrupt(name, bref.offset, format!("invalid JSON blob: {e}")))?;
            if j.as_str() != s {
                return Err(corrupt(name, bref.offset, "non-normalized JSON blob"));
            }
            Ok(Value::Json(j))
        }
        BlobKind::Bytes | BlobKind::Array => unreachable!(),
    }
}

/// Reads, CRC-verifies, and decodes one out-of-row blob referenced by `(kind, bref)` from `vfs`,
/// backing the decode output buffer with a [`rizzdb_core::TrackedBuf`] bounded by `memory`
/// (`MemoryClass::Query`, `ADR-0088`, `ADR-0113`).
///
/// # Errors
///
/// `Error::MemoryBudgetExceeded` when `bref.len` exceeds `MemoryClass::Query` share, global
/// `total_budget`, or simulated OOM (`fail_allocations`), or `Error::CheckpointCorrupted` / VFS
/// I/O errors on framing, bounds, checksum, or UTF-8/JSON failure.
pub fn read_blob_metered(
    vfs: &dyn Vfs,
    kind: BlobKind,
    bref: BlobRef,
    memory: &Arc<rizzdb_core::MemoryManager>,
) -> Result<Value> {
    let id = FileId(bref.file_id);
    let name = file_name(id, FileKind::Blob);
    if (bref.len as usize) > MAX_VALUE_BYTES {
        return Err(corrupt(
            &name,
            bref.offset,
            format!("blob length {} exceeds MAX_VALUE_BYTES", bref.len),
        ));
    }
    let rf = vfs.open_read(&name).map_err(|e| match e {
        Error::Io { .. } if matches!(vfs.exists(&name), Ok(false)) => {
            corrupt(&name, bref.offset, "referenced blob file missing")
        }
        other => other,
    })?;
    read_blob_from_file(rf.as_ref(), &name, kind, bref, memory)
}

/// Reads, CRC-verifies, and decodes one out-of-row blob through the shared [`crate::FilePool`]
/// (`ADR-0089`, `ADR-0106`), metering decode buffers through `memory`.
pub fn read_blob_pooled(
    pool: &crate::FilePool,
    kind: BlobKind,
    bref: BlobRef,
    memory: &Arc<rizzdb_core::MemoryManager>,
) -> Result<Value> {
    let id = FileId(bref.file_id);
    let name = file_name(id, FileKind::Blob);
    if (bref.len as usize) > MAX_VALUE_BYTES {
        return Err(corrupt(
            &name,
            bref.offset,
            format!("blob length {} exceeds MAX_VALUE_BYTES", bref.len),
        ));
    }
    let rf = pool
        .get_unverified_len(id, FileKind::Blob)
        .map_err(|e| match e {
            Error::Io { .. } if matches!(pool.vfs().exists(&name), Ok(false)) => {
                corrupt(&name, bref.offset, "referenced blob file missing")
            }
            other => other,
        })?;
    read_blob_from_file(rf.as_ref(), &name, kind, bref, memory)
}

/// [`BlobReader`] backed by a shared [`crate::FilePool`] (`ADR-0089`, `ADR-0106`), metering every
/// decode buffer through `memory` (`ADR-0088`, `ADR-0113`).
#[derive(Clone)]
pub struct VfsBlobReader {
    pool: Arc<crate::FilePool>,
    memory: Arc<rizzdb_core::MemoryManager>,
}

impl VfsBlobReader {
    /// Creates a blob reader backed by its own bounded [`crate::FilePool`] over `vfs`.
    #[must_use]
    pub fn new(vfs: Arc<dyn Vfs>, memory: Arc<rizzdb_core::MemoryManager>) -> Self {
        Self::with_pool(Arc::new(crate::FilePool::new(vfs, 64)), memory)
    }

    /// Creates a blob reader sharing the engine-wide [`crate::FilePool`] (`ADR-0106`).
    #[must_use]
    pub fn with_pool(pool: Arc<crate::FilePool>, memory: Arc<rizzdb_core::MemoryManager>) -> Self {
        Self { pool, memory }
    }
}

impl BlobReader for VfsBlobReader {
    fn read_blob(&self, kind: BlobKind, bref: BlobRef) -> Result<Value> {
        read_blob_pooled(&self.pool, kind, bref, &self.memory)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::SimVfs;

    #[test]
    fn blob_file_roundtrips_multi_chunk_validates_and_detects_corruption() {
        let vfs = Arc::new(SimVfs::new(8901));
        let id = FileId(42);
        let mut w = BlobFileWriter::create(vfs.as_ref(), id).unwrap();
        let big_text = "x".repeat(BLOB_CHUNK_BYTES + 123_456);
        let r_text = w.append_blob(BlobKind::Text, big_text.as_bytes()).unwrap();
        let json_val = Json::parse(r#"{"b":1,"a":[true,"hello"]}"#).unwrap();
        let r_json = w
            .append_blob(BlobKind::Json, json_val.as_str().as_bytes())
            .unwrap();
        let bytes_payload: Vec<u8> = (0..10_000).map(|i| (i % 251) as u8).collect();
        let r_bytes = w.append_blob(BlobKind::Bytes, &bytes_payload).unwrap();
        let fref = w.finish().unwrap();
        vfs.sync_dir().unwrap();

        let footer = validate_blob_file(vfs.as_ref(), fref).unwrap();
        assert_eq!(footer.blob_count, 3);
        let (un_ref, _) = validate_blob_file_unreferenced(vfs.as_ref(), id).unwrap();
        assert_eq!(un_ref, fref);

        let reader = VfsBlobReader::new(vfs.clone(), rizzdb_core::MemoryManager::unlimited());
        assert_eq!(
            reader.read_blob(BlobKind::Text, r_text).unwrap(),
            Value::text(&big_text)
        );
        assert_eq!(
            reader.read_blob(BlobKind::Json, r_json).unwrap(),
            Value::Json(json_val)
        );
        assert_eq!(
            reader.read_blob(BlobKind::Bytes, r_bytes).unwrap(),
            Value::bytes(bytes_payload)
        );

        // Corrupt a payload byte in-place: read_blob must reject with Error::CheckpointCorrupted.
        let name = file_name(id, FileKind::Blob);
        assert!(vfs.corrupt_synced_bit(&name, (r_text.offset + 64) as usize, 0));
        let err = reader.read_blob(BlobKind::Text, r_text).unwrap_err();
        assert!(
            matches!(err, Error::CheckpointCorrupted { .. }),
            "expected CheckpointCorrupted, got {err:?}"
        );
    }

    #[test]
    fn blob_reader_with_memory_meters_and_enforces_budget() {
        let vfs = Arc::new(SimVfs::new(8902));
        let id = FileId(43);
        let mut w = BlobFileWriter::create(vfs.as_ref(), id).unwrap();
        let payload = "m".repeat(4096);
        let bref = w.append_blob(BlobKind::Text, payload.as_bytes()).unwrap();
        let _ = w.finish().unwrap();
        vfs.sync_dir().unwrap();

        let mem = rizzdb_core::MemoryManager::new(64 * 1024);
        let reader = VfsBlobReader::new(vfs.clone(), Arc::clone(&mem));
        assert_eq!(
            reader.read_blob(BlobKind::Text, bref).unwrap(),
            Value::text(&payload)
        );
        // TrackedBuf released on return, peak recorded during decode.
        assert_eq!(mem.used(rizzdb_core::MemoryClass::Query), 0);
        assert!(mem.snapshot().peak(rizzdb_core::MemoryClass::Query) >= 4096);

        // Simulated OOM rejects blob read.
        mem.set_fail_allocations(true);
        assert!(matches!(
            reader.read_blob(BlobKind::Text, bref),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        mem.set_fail_allocations(false);
        assert_eq!(mem.used(rizzdb_core::MemoryClass::Query), 0);

        // Hard Query share cap rejects blobs larger than the remaining Query share (4096 > 2048).
        let tight = rizzdb_core::MemoryManager::with_shares(
            64 * 1024,
            rizzdb_core::MemoryShares::from_budget(64 * 1024).with_query(2048),
        );
        let tight_reader = VfsBlobReader::new(vfs.clone(), Arc::clone(&tight));
        assert!(matches!(
            tight_reader.read_blob(BlobKind::Text, bref),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(tight.used(rizzdb_core::MemoryClass::Query), 0);

        // Global total_budget cap rejects when other classes consume headroom.
        let global_tight = rizzdb_core::MemoryManager::new(64 * 1024);
        let _hold =
            global_tight.reserve_mandatory(rizzdb_core::MemoryClass::Cache, 64 * 1024 - 1024);
        let global_reader = VfsBlobReader::new(vfs, Arc::clone(&global_tight));
        assert!(matches!(
            global_reader.read_blob(BlobKind::Text, bref),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(global_tight.used(rizzdb_core::MemoryClass::Query), 0);
    }

    #[test]
    fn blob_reader_uses_file_pool_and_rejects_short_reads() {
        let vfs = Arc::new(SimVfs::new(8903));
        let mut refs = Vec::new();
        for i in 1..=6u64 {
            let id = FileId(100 + i);
            let mut w = BlobFileWriter::create(vfs.as_ref(), id).unwrap();
            let payload = format!("pooled-blob-{i}-{}", "z".repeat(128));
            let bref = w.append_blob(BlobKind::Text, payload.as_bytes()).unwrap();
            let _ = w.finish().unwrap();
            refs.push((bref, payload));
        }
        vfs.sync_dir().unwrap();

        let pool = Arc::new(crate::FilePool::new(vfs.clone(), 2));
        let reader =
            VfsBlobReader::with_pool(Arc::clone(&pool), rizzdb_core::MemoryManager::unlimited());
        for _ in 0..2 {
            for (bref, expected) in &refs {
                assert_eq!(
                    reader.read_blob(BlobKind::Text, *bref).unwrap(),
                    Value::text(expected)
                );
            }
        }
        let stats = pool.stats();
        assert!(stats.open <= 2, "open FDs must stay <= pool cap: {stats:?}");
        assert!(
            stats.evictions > 0,
            "expected evictions under cap=2: {stats:?}"
        );
        assert!(stats.reopens > 0, "expected pooled reopens: {stats:?}");

        // Short-read VfsReadFile (reports full file len but returns truncated slices) must return
        // CheckpointCorrupted cleanly instead of panicking on slice indexing.
        struct ShortReadFile(u64);
        impl crate::vfs::VfsReadFile for ShortReadFile {
            fn len(&self) -> Result<u64> {
                Ok(self.0)
            }
            fn read_at(&self, _offset: u64, _len: usize) -> Result<Vec<u8>> {
                Ok(vec![0u8; 2])
            }
        }
        let err = read_blob_from_file(
            &ShortReadFile(1024),
            "short.blb",
            BlobKind::Text,
            refs[0].0,
            &rizzdb_core::MemoryManager::unlimited(),
        )
        .unwrap_err();
        assert!(
            matches!(err, Error::CheckpointCorrupted { .. }),
            "expected CheckpointCorrupted on short read, got {err:?}"
        );
    }

    #[allow(clippy::unwrap_used, clippy::too_many_arguments)]
    fn verify_blob_reader_contract(
        label: &str,
        reader: &dyn BlobReader,
        text_ref: BlobRef,
        expected_text: &str,
        json_ref: BlobRef,
        expected_json: &rizzdb_core::Json,
        bytes_ref: BlobRef,
        expected_bytes: &[u8],
        missing_file_ref: BlobRef,
        oob_ref: BlobRef,
        corrupt_ref: BlobRef,
    ) {
        assert_eq!(
            reader.read_blob(BlobKind::Text, text_ref).unwrap(),
            Value::text(expected_text),
            "{label}: text blob mismatch"
        );
        assert_eq!(
            reader.read_blob(BlobKind::Json, json_ref).unwrap(),
            Value::Json(expected_json.clone()),
            "{label}: json blob mismatch"
        );
        assert_eq!(
            reader.read_blob(BlobKind::Bytes, bytes_ref).unwrap(),
            Value::bytes(expected_bytes.to_vec()),
            "{label}: bytes blob mismatch"
        );
        // Kind mismatch against stored frame must fail cleanly.
        assert!(
            matches!(
                reader.read_blob(BlobKind::Bytes, text_ref),
                Err(Error::CheckpointCorrupted { .. })
            ),
            "{label}: kind mismatch must return CheckpointCorrupted"
        );
        // Missing referenced blob file returns CheckpointCorrupted.
        assert!(
            matches!(
                reader.read_blob(BlobKind::Text, missing_file_ref),
                Err(Error::CheckpointCorrupted { .. })
            ),
            "{label}: missing referenced blob file must return CheckpointCorrupted"
        );
        // Out-of-bounds offset/length returns CheckpointCorrupted.
        assert!(
            matches!(
                reader.read_blob(BlobKind::Text, oob_ref),
                Err(Error::CheckpointCorrupted { .. })
            ),
            "{label}: OOB ref must return CheckpointCorrupted"
        );
        // Bit-flipped payload returns CheckpointCorrupted.
        assert!(
            matches!(
                reader.read_blob(BlobKind::Text, corrupt_ref),
                Err(Error::CheckpointCorrupted { .. })
            ),
            "{label}: corrupt payload must return CheckpointCorrupted"
        );
    }

    #[test]
    fn blob_reader_conformance_vfs_and_budgeted() {
        let vfs = Arc::new(SimVfs::new(8904));
        let good_id = FileId(201);
        let mut w = BlobFileWriter::create(vfs.as_ref(), good_id).unwrap();
        let text_payload = "contract-text-".repeat(200);
        let json_val = rizzdb_core::Json::parse(r#"{"suite":"blob","items":[1,2,3]}"#).unwrap();
        let bytes_payload: Vec<u8> = (0..1024).map(|i| (i % 251) as u8).collect();
        let text_ref = w
            .append_blob(BlobKind::Text, text_payload.as_bytes())
            .unwrap();
        let json_ref = w
            .append_blob(BlobKind::Json, json_val.as_str().as_bytes())
            .unwrap();
        let bytes_ref = w.append_blob(BlobKind::Bytes, &bytes_payload).unwrap();
        let _ = w.finish().unwrap();

        let corrupt_id = FileId(202);
        let mut cw = BlobFileWriter::create(vfs.as_ref(), corrupt_id).unwrap();
        let corrupt_ref = cw
            .append_blob(BlobKind::Text, "corrupt-me-".repeat(64).as_bytes())
            .unwrap();
        let _ = cw.finish().unwrap();
        vfs.sync_dir().unwrap();
        assert!(vfs.corrupt_synced_bit(
            &file_name(corrupt_id, FileKind::Blob),
            (corrupt_ref.offset + 32) as usize,
            0
        ));

        let missing_file_ref = BlobRef {
            file_id: 9999,
            offset: 16,
            len: 32,
            crc: 0,
        };
        let oob_ref = BlobRef {
            file_id: good_id.0,
            offset: u64::MAX / 2,
            len: 32,
            crc: text_ref.crc,
        };

        let vfs_reader = Arc::new(VfsBlobReader::new(
            vfs,
            rizzdb_core::MemoryManager::unlimited(),
        ));
        verify_blob_reader_contract(
            "VfsBlobReader",
            vfs_reader.as_ref(),
            text_ref,
            &text_payload,
            json_ref,
            &json_val,
            bytes_ref,
            &bytes_payload,
            missing_file_ref,
            oob_ref,
            corrupt_ref,
        );

        let budgeted = rizzdb_core::BudgetedBlobReader::new(
            Arc::clone(&vfs_reader) as Arc<dyn BlobReader>,
            rizzdb_core::ctx::SharedResources::default(),
        );
        verify_blob_reader_contract(
            "BudgetedBlobReader",
            &budgeted,
            text_ref,
            &text_payload,
            json_ref,
            &json_val,
            bytes_ref,
            &bytes_payload,
            missing_file_ref,
            oob_ref,
            corrupt_ref,
        );
        budgeted.release_all();
    }
}
