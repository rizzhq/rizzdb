//! Manifest files: format 8 (format generation C; ADR-0036), a snapshot frame in format 2's
//! layout (docs/internals/mvcc-and-transactions.md, docs/internals/storage-and-wal.md as amended) with a per-file salt, followed by edit frames
//! ([`ManifestEdit`]). A file with the manifest magic and a format byte 1 to 7 or above 8, older
//! or newer, is refused on the magic alone with `Error::UnsupportedFormat` (ADR-0036 and docs/internals/storage-and-wal.md
//! as amended), never read; format byte 0 is refused so only with a valid CRC over the whole file,
//! else it is torn. "Format 2" below names the layout of the snapshot's body, which format 8 keeps.
//!
//! A manifest is `MANIFEST-<n:020>`, and recovery uses the highest-numbered file whose snapshot
//! frame is complete and CRC-valid (docs/internals/mvcc-and-transactions.md, ADR-0036 decision 4); a torn snapshot falls back
//! to the previous file. Everything after a CRC-valid snapshot is reported, never skipped
//! (cleanup may already have deleted what an older manifest references): a snapshot that
//! breaks a structural rule of [`ManifestV2::decode_checked`], a CRC-valid edit frame that does
//! not decode or apply, a CRC-valid frame after a torn one (a hole) and a final manifest that
//! breaks a rule are `CheckpointCorrupted` ([`ManifestDecode::Corrupted`]). The first short or
//! CRC-invalid edit frame ends the log (a torn tail). A manifest of another format, and a
//! CRC-valid one of a newer binary, is unsupported, so recovery never falls back past it either.

use std::collections::BTreeMap;

use rizzdb_core::{Error, FormatKind, IndexId, Result, TableId, Timestamp};

#[cfg(test)]
use crate::codec::{Reader, Writer};
use crate::files::{FileId, FileKind, FileRef};
use crate::vfs::Vfs;

mod component_edit;
mod entries;
mod error;
mod wire;

pub use component_edit::*;
pub use entries::*;
pub use error::{
    EditDecodeError, EditDecodeErrorKind, ManifestDecodeError, ManifestError, ManifestOpFailure,
    UnsupportedManifestReason,
};
use wire::*;

/// Format 10 manifest magic (ADR-0036, docs/internals/storage-and-wal.md, ADR-0090): the format this binary writes and
/// reads, a snapshot frame (format 2's layout plus a salt, with `LsmEntry::keys` removed) and
/// edit frames.
pub const MANIFEST_V10_MAGIC: [u8; 8] = *b"RZMAN\0\0\x0a";
/// Pre-rename manifest magic prefix (formats 0–8; docs/internals/storage-and-wal.md): refused as `UnsupportedFormat`
/// so older `NX*` databases are never treated as torn or deleted by `bootstrap`.
const LEGACY_NX_MANIFEST_PREFIX: [u8; 7] = *b"NXMAN\0\0";
/// The payload version of every edit frame this binary writes and reads: it names the encoding
/// **and** the apply rules of every [`EditOp`] (ADR-0036 decision 1). Changing either is a new
/// version; an edit of another payload version is refused as a newer binary's
/// (`Error::Unsupported`, [`ManifestEdit::decode`]).
pub const EDIT_PAYLOAD_VERSION: u8 = 1;
/// An edit frame's header: `salt: u64 | seq: u64 | len: u32 | crc32c: u32`.
pub const EDIT_HEADER_LEN: usize = 8 + 8 + 4 + 4;
/// The `kind_version` of every format 2 entry kind written by this binary.
pub const ENTRY_KIND_VERSION: u8 = 1;
/// Largest manifest file (snapshot and edits; ADR-0036 decision 3: a writer rolls before an
/// edit frame would take the file above it), and largest snapshot frame (refused at encode).
pub const MAX_MANIFEST_LEN: usize = 64 << 20;
/// Largest `level_count` of an LSM tree.
pub const MAX_LSM_LEVELS: usize = 7;

const KIND_SYSTEM: u8 = 1;
const KIND_FULL_STATE: u8 = 2;
const KIND_LSM: u8 = 3;
const KIND_DERIVED: u8 = 4;
/// Kind 5, persisted derived: an older binary without persisted derived support refuses it
/// as unknown (`Unsupported`).
const KIND_PERSISTED: u8 = 5;
/// Kind 6, manifest-registered derived index segments (`ADR-0083`).
const KIND_INDEX_SEGMENTS: u8 = 6;
/// Kind 7, manifest-registered out-of-row blob files (`ADR-0089`).
const KIND_BLOBS: u8 = 7;
/// The highest entry kind this binary knows.
const KIND_LAST: u8 = KIND_BLOBS;
/// The only `state` of a kind 4 entry (`rebuild-required`).
const DERIVED_STATE_REBUILD_REQUIRED: u8 = 1;
/// The `rep` of a removed column projection's derived entry: invalid in a format 8
/// manifest (a broken rule, not a newer binary's key; ADR-0035 decision 5).
const REP_RETIRED_PROJECTION: u8 = 1;
/// Fixed part of a snapshot frame: magic, salt, `n`, `checkpoint_ts`, `next_file_id`,
/// `entry_count`.
const FIXED_LEN: usize = 8 + 8 + 8 + 8 + 8 + 4;
/// Where the salt sits in a snapshot frame (after the magic).
const SALT_AT: usize = 8;
const FILE_REF_LEN: usize = 8 + 8 + 4;
/// Smallest encoded `RunRef`: a `FileRef`, four `u64`s and two empty keys.
const MIN_RUN_REF_LEN: usize = FILE_REF_LEN + 4 * 8 + 2 * 4;
/// Fixed encoded size of one [`IndexSegmentRef`]: `FileRef` (20) + `is_base` (1) + `min_ts` (8) +
/// `max_ts` (8) + `row_count` (8).
const INDEX_SEGMENT_REF_LEN: usize = FILE_REF_LEN + 1 + 3 * 8;
/// Fixed encoded size of one [`BlobEntry`]: `table u32` (4) + `FileRef` (20) + `created_ts u64` (8).
const BLOB_ENTRY_LEN: usize = 4 + FILE_REF_LEN + 8;

/// File name of manifest `n`.
pub fn manifest_name(n: u64) -> String {
    format!("MANIFEST-{n:020}")
}

/// The number in a manifest file name.
pub fn parse_manifest_name(name: &str) -> Option<u64> {
    parse_number(name.strip_prefix("MANIFEST-")?)
}

/// The timestamp in a P0 checkpoint file name.
pub fn parse_checkpoint_name(name: &str) -> Option<Timestamp> {
    parse_number(name.strip_prefix("checkpoint-")?.strip_suffix(".ckpt")?).map(Timestamp::new)
}

fn parse_number(digits: &str) -> Option<u64> {
    (digits.len() == 20 && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}

// ---------------------------------------------------------------------------------------------
// Format 2
// ---------------------------------------------------------------------------------------------

/// A format 2 manifest: the database's components with their files and replay points.
///
/// Invariants (checked by [`ManifestV2::encode`] and [`ManifestV2::decode_checked`]): the
/// system entry's `replay_from` is `checkpoint_ts`; every encoded system and full-state entry
/// names a file; every file id (derived, segment, and blob files included) is in `1..next_file_id`
/// and referenced once; LSM trees satisfy the level rules; a persisted derived entry's
/// `replay_from` is at most `checkpoint_ts`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestV2 {
    /// Manifest number (equals the file name's).
    pub n: u64,
    /// The system component's `replay_from`: the timestamp of the last `Engine::checkpoint()`.
    pub checkpoint_ts: Timestamp,
    /// End of the id lease: every id-named file written under this manifest has a lower id.
    pub next_file_id: FileId,
    /// The system component.
    pub system: SystemEntry,
    /// Table components by table id.
    pub tables: BTreeMap<TableId, TableComponent>,
    /// Derived representations (legacy whole-snapshot `.idx`).
    pub derived: BTreeMap<RepKey, DerivedState>,
    /// Manifest-registered derived index segments by index id (`ADR-0083`).
    pub index_segments: BTreeMap<IndexId, IndexSegmentsEntry>,
    /// Manifest-registered out-of-row blob files by file id (`ADR-0089`).
    pub blobs: BTreeMap<FileId, BlobEntry>,
}

/// What decoding a manifest file found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManifestDecode {
    /// A valid manifest: the snapshot with the edits of its log applied (a torn last edit
    /// dropped).
    Valid(ManifestV2),
    /// Torn: no complete, CRC-valid snapshot frame (shorter than its framing, a CRC mismatch,
    /// or no manifest magic). Recovery falls back to an older manifest (ADR-0036 decision 4).
    Invalid(String),
    /// A CRC-valid snapshot that breaks a structural rule, a CRC-valid edit frame that does not
    /// decode or apply (or carries the wrong `seq`), a CRC-valid frame after a torn one (a
    /// hole), a final manifest that breaks a rule, or a file above [`MAX_MANIFEST_LEN`]: a
    /// writer's bug, reported as `CheckpointCorrupted` and **never** a fallback, since cleanup
    /// may already have deleted the files an older manifest references (ADR-0036 decision 4).
    Corrupted(String),
    /// A manifest this binary does not read, with the error recovery returns: the manifest
    /// magic with a format byte 1 to 9 or above 10 (or legacy `NXMAN\0\0` with byte 1 to 8),
    /// older or newer, is [`Error::UnsupportedFormat`] on the magic alone, with no CRC check,
    /// and with format byte 0 only when the CRC over the whole file is valid (ADR-0036,
    /// docs/internals/storage-and-wal.md as amended, docs/internals/storage-and-wal.md, ADR-0090: an older magic is never a fallback and never a
    /// leftover); a CRC-valid format 10 snapshot with an entry of an unknown kind or
    /// `kind_version`, or an edit with an unknown payload version or op, is a newer binary's
    /// (`Error::Unsupported`). Recovery must not fall back past either (an older manifest may
    /// name files the newer one already retired), so it fails.
    Unsupported(Error),
}

/// Pure prefix/format classification of raw manifest bytes before CRC/body decoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ManifestHeaderClass {
    /// File length exceeds `MAX_MANIFEST_LEN`.
    Oversized,
    /// Shorter than 8 bytes or unrecognized magic prefix (torn fallback).
    TornNoMagic,
    /// Format byte `0` (requires whole-file CRC check to tell torn vs unsupported format 0).
    FormatZeroCheckCrc,
    /// Legacy `NXMAN\0\0` or foreign non-zero format byte (`1..=9` or `>= 11`).
    UnsupportedFormat(u8),
    /// Current format-10 `RZMAN\0\0\x0a` header.
    CurrentV10,
}

/// Pure, allocation-free header/format-version gate for manifest files (`ADR-0036`, `docs/internals/storage-and-wal.md`).
#[inline]
pub(crate) fn classify_manifest_header(data: &[u8]) -> ManifestHeaderClass {
    if data.len() > MAX_MANIFEST_LEN {
        return ManifestHeaderClass::Oversized;
    }
    let Some(hdr) = data.first_chunk::<8>() else {
        return ManifestHeaderClass::TornNoMagic;
    };
    let prefix = [hdr[0], hdr[1], hdr[2], hdr[3], hdr[4], hdr[5], hdr[6]];
    let fmt = hdr[7];
    let current_prefix = prefix == MANIFEST_V10_MAGIC[..7];
    let legacy_nx = prefix == LEGACY_NX_MANIFEST_PREFIX && fmt < MANIFEST_V10_MAGIC[7];
    if !current_prefix && !legacy_nx {
        return ManifestHeaderClass::TornNoMagic;
    }
    if fmt == 0 {
        return ManifestHeaderClass::FormatZeroCheckCrc;
    }
    if legacy_nx || fmt != MANIFEST_V10_MAGIC[7] {
        return ManifestHeaderClass::UnsupportedFormat(fmt);
    }
    ManifestHeaderClass::CurrentV10
}

impl ManifestV2 {
    /// Decodes a manifest file, telling torn files from corrupted and unsupported ones (one
    /// format check, on byte 7 of the magic).
    ///
    /// With the 7-byte magic prefix (`RZMAN\0\0`, or legacy `NXMAN\0\0` for formats 0–8;
    /// docs/internals/storage-and-wal.md), a format byte 1 to 9 or above 10 is `UnsupportedFormat` on the magic alone,
    /// CRC or not: an older format is never a fallback or a leftover. Format byte 0 checks the
    /// CRC over the whole file first: a mismatch is `Invalid` (torn), and only a CRC-valid
    /// file is `UnsupportedFormat { found: 0 }`. The magic's bytes 5 and 6 are zero, so a file
    /// whose first bytes were written and whose rest reads as zeros has the prefix and byte 7
    /// = 0; refusing it would leave a database unopenable after a crash that tore its newest
    /// manifest.
    pub fn decode_outcome(name: &str, data: &[u8]) -> ManifestDecode {
        match classify_manifest_header(data) {
            ManifestHeaderClass::Oversized => {
                return ManifestDecode::Corrupted(format!("length {} above 64 MiB", data.len()));
            }
            ManifestHeaderClass::TornNoMagic => {
                return ManifestDecode::Invalid("torn: no manifest magic".to_owned());
            }
            ManifestHeaderClass::FormatZeroCheckCrc => {
                if check_crc(data).is_none() {
                    return ManifestDecode::Invalid("torn or CRC mismatch".to_owned());
                }
                return ManifestDecode::Unsupported(Error::unsupported_format(
                    name.to_owned(),
                    FormatKind::Manifest,
                    0,
                    u32::from(MANIFEST_V10_MAGIC[7]),
                ));
            }
            ManifestHeaderClass::UnsupportedFormat(found) => {
                return ManifestDecode::Unsupported(Error::unsupported_format(
                    name.to_owned(),
                    FormatKind::Manifest,
                    u32::from(found),
                    u32::from(MANIFEST_V10_MAGIC[7]),
                ));
            }
            ManifestHeaderClass::CurrentV10 => {}
        }
        decode_v10(name, data)
    }
}

/// The valid manifest with the highest number, if any. Torn ones (no complete, CRC-valid
/// snapshot frame) are skipped (docs/internals/mvcc-and-transactions.md's rule, ADR-0036 decision 4).
///
/// # Errors
///
/// `CheckpointCorrupted` naming the file if the highest file with a CRC-valid snapshot is
/// [`ManifestDecode::Corrupted`] (a broken snapshot, an invalid edit, a hole, a broken final
/// manifest, a file above [`MAX_MANIFEST_LEN`]): never a fallback. `UnsupportedFormat` if a
/// manifest numbered above every valid one has the manifest magic with a format byte 1 to 7 or
/// above 8 (or 0 with a valid CRC over the whole file, [`ManifestV2::decode_outcome`]), and
/// `Unsupported` if a newer binary wrote one ([`ManifestDecode::Unsupported`], naming it); I/O
/// errors.
pub fn newest_valid_manifest(vfs: &dyn Vfs, names: &[String]) -> Result<Option<ManifestV2>> {
    let mut manifests: Vec<_> = names
        .iter()
        .filter_map(|n| parse_manifest_name(n).map(|k| (k, n)))
        .collect();
    manifests.sort();
    for (_, name) in manifests.into_iter().rev() {
        // Read-only: a handle opened for writing makes an overlay filesystem copy the file.
        let file = vfs.open_read(name)?;
        let len = file.len()?;
        let outcome = if len > MAX_MANIFEST_LEN as u64 {
            // Not read: a writer never makes a file this long.
            ManifestDecode::Corrupted(format!("length {len} above 64 MiB"))
        } else {
            ManifestV2::decode_outcome(name, &file.read_all()?)
        };
        match outcome {
            ManifestDecode::Valid(m) => return Ok(Some(m)),
            ManifestDecode::Invalid(_) => {}
            ManifestDecode::Corrupted(reason) => return Err(crate::files::corrupted(name, reason)),
            ManifestDecode::Unsupported(e) => return Err(e),
        }
    }
    Ok(None)
}

impl ManifestV2 {
    /// The format 8 encoding of a manifest file holding only its snapshot frame, under `salt`
    /// (`Vfs::random_u64`, new per file; ADR-0036 decision 1).
    ///
    /// # Errors
    ///
    /// The violated rule if the manifest breaks one (an entry without a file — the in-memory
    /// manifest of an upgrade, review 13a-2.1 —, a file id outside `1..next_file_id` or
    /// referenced twice, a broken LSM tree), or if the encoding exceeds [`MAX_MANIFEST_LEN`].
    pub fn encode(&self, salt: u64) -> std::result::Result<Vec<u8>, ManifestError> {
        self.validate()?;
        let expected_len = self.encoded_len();
        if expected_len > MAX_MANIFEST_LEN {
            return Err(ManifestError::Oversized {
                what: "length",
                len: expected_len,
            });
        }
        let bytes = self.serialize(salt);
        debug_assert_eq!(
            bytes.len(),
            expected_len,
            "ManifestV2::encoded_len must match ManifestV2::serialize"
        );
        Ok(bytes)
    }

    /// Decodes a format 8 manifest file (its snapshot and its edits); `None` unless valid.
    pub fn decode(name: &str, data: &[u8]) -> Option<Self> {
        Self::decode_checked(name, data).ok()
    }

    /// [`ManifestV2::decode`], naming the reason: a torn file, a broken rule, an invalid edit
    /// or an unsupported format ([`ManifestV2::decode_outcome`]). The snapshot's rules: length ≤
    /// 64 MiB; magic and CRC; `n` equals the name;
    /// known kind and `kind_version`; entries consumed exactly; exactly one system entry,
    /// first, with `replay_from == checkpoint_ts`; table entries (kinds 2 and 3) before derived
    /// entries, tables strictly ascending by id, derived entries (kinds 4 and 5 together)
    /// strictly ascending by `(rep, id)`, so each key once; every system and full-state entry
    /// names a file; every file id (derived files included) in `1..next_file_id` and
    /// referenced once; LSM trees: `level_count` in `1..=7`, level 0 `max_ts` non-increasing,
    /// levels ≥ 1 sorted by `min_key` with `max_key[i] < min_key[i+1]`, every run `min_key ≤
    /// max_key` and `min_ts ≤ max_ts ≤ replay_from`; a kind 5 entry's `replay_from ≤
    /// checkpoint_ts`. The manifest after the last
    /// edit satisfies the same in-memory rules ([`ManifestV2::check`]).
    pub fn decode_checked(
        name: &str,
        data: &[u8],
    ) -> std::result::Result<Self, ManifestDecodeError> {
        match Self::decode_outcome(name, data) {
            ManifestDecode::Valid(m) => Ok(m),
            ManifestDecode::Invalid(reason) => Err(ManifestDecodeError::Invalid(reason)),
            ManifestDecode::Corrupted(reason) => Err(ManifestDecodeError::Corrupted(reason)),
            ManifestDecode::Unsupported(e) => Err(ManifestDecodeError::Unsupported(e)),
        }
    }

    /// The in-memory rules of [`ManifestV2::decode_checked`] (every rule but the byte-level
    /// ones): recovery checks them on the manifest after the last edit (ADR-0036 decision 4).
    ///
    /// # Errors
    ///
    /// The violated rule.
    pub fn check(&self) -> std::result::Result<(), ManifestError> {
        self.validate()
    }

    /// The oldest replay point over the system, table and **persisted** derived components:
    /// WAL replay starts after it, and segments are retained back to it. Derived
    /// `rebuild-required` entries never hold the WAL (docs/internals/storage-and-wal.md as amended).
    pub fn min_replay_from(&self) -> Timestamp {
        self.tables
            .values()
            .map(TableComponent::replay_from)
            .chain(self.derived.values().filter_map(DerivedState::replay_from))
            .chain(self.index_segments.values().map(|e| e.replay_from))
            .fold(self.system.replay_from, Timestamp::min)
    }

    /// The highest replay point over the system, table, persisted derived, and index segment
    /// components: a record at or below it is held by some durable component and cannot be dropped.
    pub fn max_replay_from(&self) -> Timestamp {
        self.tables
            .values()
            .map(TableComponent::replay_from)
            .chain(self.derived.values().filter_map(DerivedState::replay_from))
            .chain(self.index_segments.values().map(|e| e.replay_from))
            .fold(self.system.replay_from, Timestamp::max)
    }

    /// The persisted derived entries (kind 5) with their keys.
    pub fn persisted_derived(&self) -> impl Iterator<Item = (RepKey, &DerivedEntry)> + '_ {
        self.derived
            .iter()
            .filter_map(|(k, s)| s.persisted().map(|e| (*k, e)))
    }

    /// Every file the manifest references with its kind: system, full-state, run, index, and
    /// index segment files (cleanup, `retire_replaced`, the orphan scan and the "referenced once"
    /// rule see them).
    pub fn files(&self) -> impl Iterator<Item = (FileKind, FileRef)> + '_ {
        self.system
            .file
            .into_iter()
            .map(|f| (FileKind::System, f))
            .chain(self.tables.values().flat_map(TableComponent::files))
            .chain(
                self.persisted_derived()
                    .map(|(k, e)| (k.file_kind(), e.file)),
            )
            .chain(
                self.index_segments
                    .values()
                    .flat_map(IndexSegmentsEntry::files),
            )
            .chain(self.blobs.values().map(|b| (FileKind::Blob, b.file)))
    }
}

// ---------------------------------------------------------------------------------------------
// Edits
// ---------------------------------------------------------------------------------------------

mod edit;
pub use edit::{EditOp, EditUndo, ManifestEdit, edit_frame};

#[cfg(test)]
mod tests;
