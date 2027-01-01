//! File ids, id-named data files and their common envelope (docs/internals/storage-and-wal.md as amended).
//!
//! Every data file of a format 2 database is named `<id:020>.<ext>` by a [`FileId`] that is
//! never reused, starts with a 16-byte header (the kind's magic and the id) and is referenced
//! by a manifest through a [`FileRef`] (id, length, footer CRC). System, table, and index files
//! end with the 32-byte [`SmallFooter`]; run files have their own footer with the same role. A
//! file no durable manifest references is an orphan: id-named files are written in place, synced,
//! and only a manifest makes them reachable.

use rizzdb_core::{Error, Result};

use crate::CodecError;
use crate::vfs::{Vfs, VfsFile, VfsReadFile};

/// A data file's identity; the file is named `<id:020>.<ext>`. Ids are never reused, and every
/// id-named file that exists has an id below the `next_file_id` of a durable manifest (the id
/// lease, docs/internals/storage-and-wal.md). Id 0 names no file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileId(pub u64);

impl FileId {
    /// The raw id.
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// The kind of an id-named file, which fixes its extension and header magic.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FileKind {
    /// The system component (`.sys`): catalog history and `next_txn_id`.
    System,
    /// A full-state table component (`.tbl`).
    Table,
    /// An LSM run (`.run`).
    Run,
    /// A persisted bitmap index (`.idx`): a small file (envelope and
    /// [`SmallFooter`]).
    Index,
    /// An immutable derived index segment (`.seg`, `ADR-0083`): bitmap, JSON path, or full-text
    /// segment with its own CRC-32C footer (`RZSF`).
    IndexSegment,
    /// An immutable out-of-row blob file (`.blb`, `ADR-0089`) carrying large `Text`, `Json`, and
    /// `Bytes` payloads in CRC-32C-checked chunks with a 32-byte `RZBF` footer.
    Blob,
}

impl FileKind {
    /// Every kind.
    pub const ALL: [FileKind; 6] = [
        FileKind::System,
        FileKind::Table,
        FileKind::Run,
        FileKind::Index,
        FileKind::IndexSegment,
        FileKind::Blob,
    ];

    /// The file name extension.
    pub const fn ext(self) -> &'static str {
        match self {
            FileKind::System => "sys",
            FileKind::Table => "tbl",
            FileKind::Run => "run",
            FileKind::Index => "idx",
            FileKind::IndexSegment => "seg",
            FileKind::Blob => "blb",
        }
    }

    /// Whether files of this kind end with the [`SmallFooter`] (system, table and index
    /// files); runs, index segments, and blob files have their own footers.
    pub const fn is_small(self) -> bool {
        matches!(self, FileKind::System | FileKind::Table | FileKind::Index)
    }

    /// The header magic (bytes 0..8 of the file; the last byte is the format version; docs/internals/storage-and-wal.md).
    pub const fn magic(self) -> [u8; 8] {
        match self {
            FileKind::System => *b"RZSYS\0\0\x01",
            FileKind::Table => *b"RZTBL\0\0\x01",
            FileKind::Run => *b"RZRUN\0\0\x01",
            // Version 2 (positions and bands); a version 1 file fails validation and the
            // index is rebuilt (a derived file).
            FileKind::Index => *b"RZIDX\0\0\x02",
            FileKind::IndexSegment => *b"RZSEG\0\0\x01",
            FileKind::Blob => *b"RZBLB\0\0\x01",
        }
    }
}

/// The name of file `id` of `kind`: `<id:020>.<ext>`.
pub fn file_name(id: FileId, kind: FileKind) -> String {
    format!("{:020}.{}", id.0, kind.ext())
}

/// The id and kind in an id-named file's name: exactly 20 decimal digits, `.`, a known
/// extension. Any other name (manifests, WAL segments, P0 checkpoints, `.tmp`) is `None`.
pub fn parse_file_name(name: &str) -> Option<(FileId, FileKind)> {
    let (digits, ext) = name.split_once('.')?;
    if digits.len() != 20 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let kind = FileKind::ALL.into_iter().find(|k| k.ext() == ext)?;
    Some((FileId(digits.parse().ok()?), kind))
}

/// What a manifest records about a file: enough to detect a missing, truncated or replaced
/// file without reading its body.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileRef {
    /// The file's id (its name).
    pub id: FileId,
    /// The file's length in bytes.
    pub len: u64,
    /// The CRC stored in the file's footer (for small files [`SmallFooter`]'s `footer_crc`).
    pub footer_crc: u32,
}

/// Ids a manifest leases at a time: `next_file_id` is the end of the lease, and the
/// checkpointer writes a manifest extending it before handing out an id beyond it.
pub const FILE_ID_LEASE: u64 = 1_024;

/// Length of the common header: magic (8 bytes) and id (u64 LE).
pub const HEADER_LEN: usize = 16;
/// Length of the small-file footer.
pub const SMALL_FOOTER_LEN: usize = 32;
/// Magic of the small-file footer (docs/internals/storage-and-wal.md).
pub const SMALL_FOOTER_MAGIC: [u8; 4] = *b"RZFT";

/// The common 16-byte header of an id-named file.
pub fn encode_header(kind: FileKind, id: FileId) -> [u8; HEADER_LEN] {
    let mut out = [0; HEADER_LEN];
    out[..8].copy_from_slice(&kind.magic());
    out[8..].copy_from_slice(&id.0.to_le_bytes());
    out
}

/// Checks a header against the expected kind and id; the error names the failed check (`docs/internals/crates-and-errors.md`).
pub fn check_header(
    bytes: &[u8],
    kind: FileKind,
    id: FileId,
) -> std::result::Result<(), crate::codec::CodecError> {
    use crate::codec::CodecError;
    if bytes.len() < HEADER_LEN {
        return Err(CodecError::Corrupt("header truncated"));
    }
    if bytes[..8] != kind.magic() {
        return Err(CodecError::BadMagic {
            what: "header magic",
        });
    }
    let found = u64::from_le_bytes(bytes[8..16].try_into().expect("8 bytes"));
    if found != id.0 {
        return Err(CodecError::FileIdMismatch {
            found,
            expected: id.0,
        });
    }
    Ok(())
}

/// The footer of system and table files (32 bytes at `len − 32`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SmallFooter {
    /// Bytes between the header and the footer: `len = 16 + body_len + 32`.
    pub body_len: u64,
    /// System: catalog records; table: rows.
    pub count: u64,
    /// crc32c(header ‖ body).
    pub body_crc: u32,
}

impl SmallFooter {
    /// The footer bytes; the last four are the footer CRC over the first 28.
    pub fn encode(&self) -> [u8; SMALL_FOOTER_LEN] {
        let mut out = [0; SMALL_FOOTER_LEN];
        out[0..8].copy_from_slice(&self.body_len.to_le_bytes());
        out[8..16].copy_from_slice(&self.count.to_le_bytes());
        out[16..20].copy_from_slice(&self.body_crc.to_le_bytes());
        // 20..24 reserved, 0.
        out[24..28].copy_from_slice(&SMALL_FOOTER_MAGIC);
        let crc = crate::crc32c(&out[..28]);
        out[28..32].copy_from_slice(&crc.to_le_bytes());
        out
    }

    /// Decodes a footer, returning it with its `footer_crc`; the error names the failed check.
    pub fn decode(bytes: &[u8]) -> std::result::Result<(SmallFooter, u32), CodecError> {
        let bytes: &[u8; SMALL_FOOTER_LEN] = bytes
            .try_into()
            .map_err(|_| CodecError::Corrupt("footer truncated"))?;
        if bytes[24..28] != SMALL_FOOTER_MAGIC {
            return Err(CodecError::BadMagic {
                what: "footer magic",
            });
        }
        let crc = u32::from_le_bytes(bytes[28..32].try_into().expect("4 bytes"));
        if crate::crc32c(&bytes[..28]) != crc {
            return Err(CodecError::CrcMismatch { what: "footer CRC" });
        }
        if bytes[20..24] != [0; 4] {
            return Err(CodecError::Corrupt("footer reserved bytes"));
        }
        let footer = SmallFooter {
            body_len: u64::from_le_bytes(bytes[0..8].try_into().expect("8 bytes")),
            count: u64::from_le_bytes(bytes[8..16].try_into().expect("8 bytes")),
            body_crc: u32::from_le_bytes(bytes[16..20].try_into().expect("4 bytes")),
        };
        Ok((footer, crc))
    }
}

/// The error for a referenced file that is not what its manifest recorded (the name
/// `CheckpointCorrupted` is kept for every component file).
pub fn corrupted(file: &str, reason: impl std::fmt::Display) -> Error {
    Error::checkpoint_corrupted(file.to_owned(), reason.to_string())
}

/// Writes a small id-named file (system or table) in place: header, body, footer, `sync`.
/// The caller syncs the directory before a manifest references the file. The body CRC is
/// computed incrementally; the writer itself buffers nothing (callers append encoded chunks).
/// A failed append poisons the writer (the file may hold a partial append): every later call
/// fails, so a file whose bytes are unknown is never referenced.
pub struct SmallFileWriter {
    file: Box<dyn VfsFile>,
    name: String,
    id: FileId,
    body_len: u64,
    crc: u32,
    poisoned: bool,
}

impl SmallFileWriter {
    /// Creates `<id>.<ext>` and writes its header.
    ///
    /// # Panics
    ///
    /// For [`FileKind::Run`] (uses its own footer).
    pub fn create(vfs: &dyn Vfs, kind: FileKind, id: FileId) -> Result<Self> {
        assert!(kind.is_small(), "{kind:?} files are not small files");
        let name = file_name(id, kind);
        let mut file = vfs.create(&name)?;
        let header = encode_header(kind, id);
        file.append(&header)?;
        Ok(Self {
            file,
            name,
            id,
            body_len: 0,
            crc: crate::crc32c(&header),
            poisoned: false,
        })
    }

    /// The file's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    fn poisoned_error(&self) -> Error {
        corrupted(&self.name, "writer poisoned by an earlier append error")
    }

    /// Appends body bytes.
    ///
    /// # Errors
    ///
    /// The append's error (the writer is poisoned from then on), or the poisoned error.
    pub fn append(&mut self, body: &[u8]) -> Result<()> {
        if self.poisoned {
            return Err(self.poisoned_error());
        }
        if let Err(e) = self.file.append(body) {
            self.poisoned = true;
            return Err(e);
        }
        self.crc = crate::crc32c_append(self.crc, body);
        self.body_len += body.len() as u64;
        Ok(())
    }

    /// Appends the footer with `count`, syncs the file (metadata included: it is new) and
    /// returns the reference a manifest records, after checking that the file's length is
    /// `48 + body_len`.
    ///
    /// # Errors
    ///
    /// The poisoned error after a failed append, the append, sync or length errors.
    pub fn finish(mut self, count: u64) -> Result<FileRef> {
        if self.poisoned {
            return Err(self.poisoned_error());
        }
        let footer = SmallFooter {
            body_len: self.body_len,
            count,
            body_crc: self.crc,
        };
        let bytes = footer.encode();
        self.file.append(&bytes)?;
        self.file.sync()?;
        let len = (HEADER_LEN + SMALL_FOOTER_LEN) as u64 + self.body_len;
        let actual = self.file.len()?;
        if actual != len {
            return Err(corrupted(
                &self.name,
                format!("length {actual} after sync, expected {len}"),
            ));
        }
        Ok(FileRef {
            id: self.id,
            len,
            footer_crc: u32::from_le_bytes(bytes[28..32].try_into().expect("4 bytes")),
        })
    }
}

/// A small file whose reference, footer and header were verified; the body is not read yet.
pub struct VerifiedSmallFile {
    /// The open file, read-only: a file the manifest references is never written again, and a
    /// handle opened for writing would make some filesystems copy it whole (an overlay's
    /// copy-up, into memory in a container) to be read.
    pub file: Box<dyn VfsReadFile>,
    /// Its name.
    pub name: String,
    /// Its footer.
    pub footer: SmallFooter,
    header_crc: u32,
}

impl VerifiedSmallFile {
    /// Reads the whole body and checks `body_crc` (system files; table files stream with
    /// [`VerifiedSmallFile::read_body_at`] and check the CRC at the end).
    pub fn read_body(&self) -> Result<Vec<u8>> {
        let len = usize::try_from(self.footer.body_len)
            .map_err(|_| corrupted(&self.name, "body length"))?;
        let body = self.read_body_at(0, len)?;
        let crc = crate::crc32c_append(self.header_crc(), &body);
        if crc != self.footer.body_crc {
            return Err(corrupted(&self.name, "body CRC"));
        }
        Ok(body)
    }

    /// Reads `len` body bytes at body offset `offset` (no CRC check).
    pub fn read_body_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        if offset.saturating_add(len as u64) > self.footer.body_len {
            return Err(corrupted(&self.name, "body read beyond its length"));
        }
        let bytes = self.file.read_at(HEADER_LEN as u64 + offset, len)?;
        if bytes.len() != len {
            return Err(corrupted(&self.name, "body truncated"));
        }
        Ok(bytes)
    }

    /// The CRC of the header, the seed of `body_crc` for a streaming check.
    pub fn header_crc(&self) -> u32 {
        self.header_crc
    }
}

/// Opens a small file a manifest references and checks, in order: present in
/// the listing `names` (sorted, as [`Vfs::list`] returns it), `len` equal, footer magic and
/// `footer_crc` valid and equal to the reference, header magic and id, and `16 + body_len + 32
/// == len`. Every failure is `CheckpointCorrupted` naming the file and the check.
pub fn open_small_file(
    vfs: &dyn Vfs,
    names: &[String],
    kind: FileKind,
    r: &FileRef,
) -> Result<VerifiedSmallFile> {
    assert!(kind.is_small(), "{kind:?} files are not small files");
    let name = file_name(r.id, kind);
    if names.binary_search(&name).is_err() {
        return Err(corrupted(&name, "file missing"));
    }
    let file = vfs.open_read(&name)?;
    let len = file.len()?;
    if len != r.len {
        return Err(corrupted(
            &name,
            format!("length {len}, manifest says {}", r.len),
        ));
    }
    let min = (HEADER_LEN + SMALL_FOOTER_LEN) as u64;
    if len < min {
        return Err(corrupted(&name, "shorter than header and footer"));
    }
    let footer_bytes = file.read_at(len - SMALL_FOOTER_LEN as u64, SMALL_FOOTER_LEN)?;
    let (footer, footer_crc) =
        SmallFooter::decode(&footer_bytes).map_err(|e| corrupted(&name, e))?;
    if footer_crc != r.footer_crc {
        return Err(corrupted(&name, "footer CRC does not match the manifest"));
    }
    let header = file.read_at(0, HEADER_LEN)?;
    check_header(&header, kind, r.id).map_err(|e| corrupted(&name, e))?;
    if footer.body_len != len - min {
        return Err(corrupted(&name, "footer body length"));
    }
    Ok(VerifiedSmallFile {
        file,
        name,
        footer,
        header_crc: crate::crc32c(&header),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::SimVfs;
    use proptest::prelude::*;

    #[test]
    fn names_round_trip_and_reject_others() {
        for kind in FileKind::ALL {
            for id in [0, 1, 1_024, u64::MAX] {
                let name = file_name(FileId(id), kind);
                assert_eq!(name.len(), 24);
                assert_eq!(parse_file_name(&name), Some((FileId(id), kind)));
            }
        }
        for bad in [
            "MANIFEST-00000000000000000001",
            "wal-00000000000000000001.log",
            "checkpoint-00000000000000000001.ckpt",
            "0000000000000000001.sys",
            "000000000000000000001.sys",
            "00000000000000000001.ckpt",
            "00000000000000000001.sys.tmp",
            "0000000000000000000x.tbl",
            "+0000000000000000001.tbl",
            "99999999999999999999.run",
        ] {
            assert_eq!(parse_file_name(bad), None, "{bad}");
        }
    }

    fn write(vfs: &SimVfs, kind: FileKind, id: u64, body: &[u8], count: u64) -> FileRef {
        let mut w = SmallFileWriter::create(vfs, kind, FileId(id)).unwrap();
        // Two appends: the CRC is incremental.
        let (a, b) = body.split_at(body.len() / 2);
        w.append(a).unwrap();
        w.append(b).unwrap();
        w.finish(count).unwrap()
    }

    fn open_and_read(vfs: &SimVfs, kind: FileKind, r: &FileRef) -> Result<(SmallFooter, Vec<u8>)> {
        let f = open_small_file(vfs, &vfs.list()?, kind, r)?;
        let body = f.read_body()?;
        Ok((f.footer, body))
    }

    fn reason(e: Error) -> String {
        match e {
            Error::CheckpointCorrupted(c) => c.reason,
            other => panic!("expected CheckpointCorrupted, got {other:?}"),
        }
    }

    /// Replaces file `name`'s bytes.
    fn rewrite(vfs: &SimVfs, name: &str, bytes: &[u8]) {
        if vfs.list().unwrap().iter().any(|n| n == name) {
            vfs.overwrite(name, bytes.to_vec());
        } else {
            let mut f = vfs.create(name).unwrap();
            f.append(bytes).unwrap();
            f.sync().unwrap();
        }
    }

    proptest! {
        #![proptest_config(rizzdb_seed::proptest_config())]

        /// System and table envelopes round-trip any body; every truncation and every
        /// single-bit flip is detected (`CheckpointCorrupted`).
        #[test]
        fn slow_envelope_round_trip_truncation_and_bit_flips(
            body in prop::collection::vec(any::<u8>(), 0..64),
            count in any::<u64>(),
            id in 1u64..5_000,
            table in any::<bool>(),
        ) {
            let kind = if table { FileKind::Table } else { FileKind::System };
            let vfs = SimVfs::new(0);
            let r = write(&vfs, kind, id, &body, count);
            let name = file_name(FileId(id), kind);
            prop_assert_eq!(r.len, (16 + body.len() + 32) as u64);
            let (footer, read) = open_and_read(&vfs, kind, &r).unwrap();
            prop_assert_eq!(footer.count, count);
            prop_assert_eq!(&read, &body);
            let bytes = vfs.open(&name).unwrap().read_all().unwrap();
            for cut in 0..bytes.len() {
                rewrite(&vfs, &name, &bytes[..cut]);
                let detected = matches!(
                    open_and_read(&vfs, kind, &r),
                    Err(Error::CheckpointCorrupted(_))
                );
                prop_assert!(detected, "cut {} undetected", cut);
            }
            for bit in 0..bytes.len() * 8 {
                let mut flipped = bytes.clone();
                flipped[bit / 8] ^= 1 << (bit % 8);
                rewrite(&vfs, &name, &flipped);
                let detected = matches!(
                    open_and_read(&vfs, kind, &r),
                    Err(Error::CheckpointCorrupted(_))
                );
                prop_assert!(detected, "bit {} undetected", bit);
            }
        }
    }

    #[test]
    fn each_check_is_named() {
        let vfs = SimVfs::new(0);
        let kind = FileKind::Table;
        let r = write(&vfs, kind, 7, b"some body bytes", 3);
        let name = file_name(FileId(7), kind);
        let good = vfs.open(&name).unwrap().read_all().unwrap();

        // Missing.
        let other = FileRef { id: FileId(8), ..r };
        assert_eq!(
            reason(open_and_read(&vfs, kind, &other).unwrap_err()),
            "file missing"
        );
        // Wrong kind: the name differs, so the file is missing.
        assert_eq!(
            reason(open_and_read(&vfs, FileKind::System, &r).unwrap_err()),
            "file missing"
        );
        // Length.
        let longer = FileRef {
            len: r.len + 1,
            ..r
        };
        assert!(reason(open_and_read(&vfs, kind, &longer).unwrap_err()).starts_with("length"));
        // Footer CRC differs from the reference (a replaced file).
        let replaced = FileRef {
            footer_crc: r.footer_crc ^ 1,
            ..r
        };
        assert_eq!(
            reason(open_and_read(&vfs, kind, &replaced).unwrap_err()),
            "footer CRC does not match the manifest"
        );
        // Footer magic and CRC.
        let mut bad = good.clone();
        let at = bad.len() - 8;
        bad[at] ^= 1;
        rewrite(&vfs, &name, &bad);
        assert_eq!(
            reason(open_and_read(&vfs, kind, &r).unwrap_err()),
            "footer magic"
        );
        let mut bad = good.clone();
        let at = bad.len() - 32;
        bad[at] ^= 1;
        rewrite(&vfs, &name, &bad);
        assert_eq!(
            reason(open_and_read(&vfs, kind, &r).unwrap_err()),
            "footer CRC"
        );
        // Wrong id in the header: a file copied under another id's name, its footer intact.
        let mut copy = good.clone();
        rewrite(&vfs, &name, &copy);
        let renamed = file_name(FileId(9), kind);
        rewrite(&vfs, &renamed, &copy);
        let as_nine = FileRef { id: FileId(9), ..r };
        assert!(
            reason(open_and_read(&vfs, kind, &as_nine).unwrap_err())
                .starts_with("header id 7 does not match the file id 9")
        );
        // Header magic: a table file under a system name.
        let sys = file_name(FileId(7), FileKind::System);
        rewrite(&vfs, &sys, &copy);
        assert_eq!(
            reason(open_and_read(&vfs, FileKind::System, &r).unwrap_err()),
            "header magic"
        );
        // Body CRC.
        copy[HEADER_LEN] ^= 1;
        rewrite(&vfs, &name, &copy);
        assert_eq!(
            reason(open_and_read(&vfs, kind, &r).unwrap_err()),
            "body CRC"
        );
    }

    /// `.idx` and `.seg` names and magics; index files are small files, runs and index segments are not.
    #[test]
    fn index_kind_and_segment_kind() {
        assert_eq!(
            parse_file_name("00000000000000000042.seg"),
            Some((FileId(42), FileKind::IndexSegment))
        );
        assert_eq!(FileKind::IndexSegment.magic(), *b"RZSEG\0\0\x01");
        assert!(!FileKind::IndexSegment.is_small());
        assert_eq!(
            parse_file_name("00000000000000000043.idx"),
            Some((FileId(43), FileKind::Index))
        );
        assert_eq!(FileKind::Index.magic(), *b"RZIDX\0\0\x02");
        let small: Vec<FileKind> = FileKind::ALL.into_iter().filter(|k| k.is_small()).collect();
        assert_eq!(small, [FileKind::System, FileKind::Table, FileKind::Index]);
        let vfs = SimVfs::new(0);
        let r = write(&vfs, FileKind::Index, 11, b"bitmaps", 2);
        let (footer, body) = open_and_read(&vfs, FileKind::Index, &r).unwrap();
        assert_eq!((footer.count, body.as_slice()), (2, b"bitmaps".as_slice()));
        // An index file under a table's name fails the header check.
        let copy = vfs
            .open(&file_name(FileId(11), FileKind::Index))
            .unwrap()
            .read_all()
            .unwrap();
        rewrite(&vfs, &file_name(FileId(11), FileKind::Table), &copy);
        assert_eq!(
            reason(open_and_read(&vfs, FileKind::Table, &r).unwrap_err()),
            "header magic"
        );
        let run = std::panic::catch_unwind(|| {
            SmallFileWriter::create(&SimVfs::new(0), FileKind::Run, FileId(1)).map(|_| ())
        });
        assert!(run.is_err(), "runs are not small files");
    }

    #[test]
    fn writer_is_poisoned_by_a_failed_append() {
        let vfs = SimVfs::new(3);
        let mut w = SmallFileWriter::create(&vfs, FileKind::Table, FileId(5)).unwrap();
        w.append(b"ok").unwrap();
        vfs.fail_writes(1.0);
        assert!(w.append(b"lost").is_err());
        vfs.clear_faults();
        assert!(reason(w.append(b"more").unwrap_err()).contains("poisoned"));
        assert!(reason(w.finish(1).unwrap_err()).contains("poisoned"));
    }

    #[test]
    fn short_body_read_is_named() {
        let vfs = SimVfs::new(0);
        let r = write(&vfs, FileKind::System, 3, b"abcdef", 1);
        let f = open_small_file(&vfs, &vfs.list().unwrap(), FileKind::System, &r).unwrap();
        // The file shrinks after it was verified (a concurrent truncation or a lying device).
        vfs.overwrite(&file_name(FileId(3), FileKind::System), b"short".to_vec());
        assert_eq!(reason(f.read_body().unwrap_err()), "body truncated");
    }

    #[test]
    fn footer_decode_rejects_reserved_bytes() {
        let mut bytes = SmallFooter {
            body_len: 1,
            count: 2,
            body_crc: 3,
        }
        .encode();
        bytes[20] = 1;
        let crc = crate::crc32c(&bytes[..28]);
        bytes[28..].copy_from_slice(&crc.to_le_bytes());
        assert_eq!(
            SmallFooter::decode(&bytes),
            Err(CodecError::Corrupt("footer reserved bytes"))
        );
    }
}
