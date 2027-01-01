//! The manifest's byte layout (the format trust boundary): frames, CRCs, every `put_*` and
//! `get_*`, and [`ManifestV2`]'s snapshot encoding and decoding.

use std::collections::BTreeMap;

use rizzdb_core::{Error, IndexId, TableId, Timestamp};

use super::{
    BLOB_ENTRY_LEN, BlobEntry, DERIVED_STATE_REBUILD_REQUIRED, DerivedEntry, DerivedState,
    EDIT_HEADER_LEN, ENTRY_KIND_VERSION, EditDecodeError, FIXED_LEN, FullStateEntry,
    INDEX_SEGMENT_REF_LEN, IndexSegmentFamily, IndexSegmentRef, IndexSegmentsEntry, IndexTreeEntry,
    IndexTreeState, KIND_BLOBS, KIND_DERIVED, KIND_FULL_STATE, KIND_INDEX_SEGMENTS, KIND_LAST,
    KIND_LSM, KIND_PERSISTED, KIND_SYSTEM, LsmEntry, LsmTree, LsmTreeKind, MANIFEST_V10_MAGIC,
    MAX_LSM_LEVELS, MIN_RUN_REF_LEN, ManifestDecode, ManifestEdit, ManifestError, ManifestV2,
    REP_RETIRED_PROJECTION, RepKey, RunRef, SALT_AT, SystemEntry, TableComponent,
    UnsupportedManifestReason, parse_manifest_name,
};
use crate::codec::{CodecError, Reader, Writer};
use crate::files::{FileId, FileRef};

/// Appends the CRC of everything written.
pub(super) fn seal(w: Writer) -> Vec<u8> {
    let mut bytes = w.into_bytes();
    let crc = crate::crc32c(&bytes);
    bytes.extend_from_slice(&crc.to_le_bytes());
    bytes
}

/// The bytes before a valid trailing CRC.
pub(super) fn check_crc(data: &[u8]) -> Option<&[u8]> {
    let (body, crc) = data.split_at_checked(data.len().checked_sub(4)?)?;
    (crate::crc32c(body).to_le_bytes() == crc).then_some(body)
}

/// The length of the snapshot frame at the start of a format 10 file, CRC included, from its
/// framing (`entry_count` and each entry's `body_len`); the reason if the framing runs past the
/// file (a torn snapshot).
fn snapshot_frame_len(data: &[u8]) -> std::result::Result<usize, ManifestError> {
    let mut r = Reader::new(data);
    r.bytes(FIXED_LEN - 4)
        .map_err(|_| ManifestError::TornSnapshot {
            entry: None,
            reason: "torn: shorter than the fixed part",
        })?;
    // Each entry is at least its 6-byte framing.
    let count = r.count(6).map_err(|_| ManifestError::TornSnapshot {
        entry: None,
        reason: "torn: entry_count exceeds the file",
    })?;
    for i in 0..count {
        let framed = r.bytes(2).and_then(|_| r.u32());
        let len = framed.map_err(|_| ManifestError::TornSnapshot {
            entry: Some(i),
            reason: "framing past the file",
        })?;
        r.bytes(len as usize)
            .map_err(|_| ManifestError::TornSnapshot {
                entry: Some(i),
                reason: "body_len exceeds the file",
            })?;
    }
    r.bytes(4).map_err(|_| ManifestError::TornSnapshot {
        entry: None,
        reason: "torn: no room for the snapshot's CRC",
    })?;
    Ok(data.len() - r.remaining())
}

/// Recovery's read of one format 10 file (ADR-0036 decision 4, docs/internals/storage-and-wal.md, ADR-0090): the snapshot,
/// then the edit frames in order up to the first short or CRC-invalid one, the hole check over the
/// rest, and the final rules.
pub(super) fn decode_v10(name: &str, data: &[u8]) -> ManifestDecode {
    let end = match snapshot_frame_len(data) {
        Ok(end) => end,
        Err(reason) => return ManifestDecode::Invalid(reason.to_string()),
    };
    let Some(body) = check_crc(&data[..end]) else {
        return ManifestDecode::Invalid("torn or CRC mismatch".to_owned());
    };
    if let Some((i, reason)) = unsupported_entry(body) {
        return newer_binary(name, &format!("entry {i}: {reason}"));
    }
    let mut m = match ManifestV2::decode_body(name, body) {
        Ok(m) => m,
        Err(rule) => return ManifestDecode::Corrupted(format!("snapshot: {rule}")),
    };
    let salt = u64::from_le_bytes(body[SALT_AT..SALT_AT + 8].try_into().expect("8 bytes"));
    let mut at = end;
    let mut seq = 0u64;
    while let Some((frame_seq, payload)) = edit_frame_at(data, at, salt) {
        if frame_seq != seq + 1 {
            return ManifestDecode::Corrupted(format!(
                "edit frame at offset {at}: seq {frame_seq}, expected {}",
                seq + 1
            ));
        }
        let edit = match ManifestEdit::decode(payload) {
            Ok(edit) => edit,
            Err(
                err @ EditDecodeError {
                    kind: super::EditDecodeErrorKind::Unsupported(_),
                    ..
                },
            ) => {
                return newer_binary(name, &format!("edit {frame_seq}: {err}"));
            }
            Err(
                err @ EditDecodeError {
                    kind: super::EditDecodeErrorKind::Invalid(_),
                    ..
                },
            ) => {
                return ManifestDecode::Corrupted(format!("edit {frame_seq}: {err}"));
            }
        };
        if let Err(reason) = edit.apply_to(&mut m) {
            return ManifestDecode::Corrupted(format!("edit {frame_seq} does not apply: {reason}"));
        }
        seq = frame_seq;
        at += EDIT_HEADER_LEN + payload.len();
    }
    // The hole check: a single writer appends a frame only after the previous one synced and
    // never appends after a failure, so a genuine tear is the last frame. Any CRC-valid frame
    // of this file after it with a higher `seq` is an acknowledged edit that must not be
    // dropped (the WAL's salted-tear rule).
    let salt_bytes = salt.to_le_bytes();
    for i in at..data.len().saturating_sub(EDIT_HEADER_LEN - 1) {
        if data[i..i + 8] == salt_bytes
            && let Some((later, _)) = edit_frame_at(data, i, salt)
            && later > seq
        {
            return ManifestDecode::Corrupted(format!(
                "a CRC-valid edit frame (seq {later}, offset {i}) after the tear at offset {at} \
                 (a hole after edit {seq})"
            ));
        }
    }
    if let Err(rule) = m.check() {
        return ManifestDecode::Corrupted(format!("after {seq} edits: {rule}"));
    }
    ManifestDecode::Valid(m)
}

/// The [`ManifestDecode::Unsupported`] of a CRC-valid format 8 manifest `name` that a newer
/// binary wrote (`reason`: an unknown entry kind, `kind_version`, edit payload version or op).
fn newer_binary(name: &str, reason: &str) -> ManifestDecode {
    ManifestDecode::Unsupported(Error::Unsupported {
        message: format!("{name} was written by a newer binary: {reason}"),
    })
}

/// The complete, CRC-valid edit frame of this file (`salt`) at `at`, as its `seq` and payload;
/// `None` if it is short, of another salt or fails its CRC.
fn edit_frame_at(data: &[u8], at: usize, salt: u64) -> Option<(u64, &[u8])> {
    let header = data.get(at..at.checked_add(EDIT_HEADER_LEN)?)?;
    let u64_at = |i: usize| u64::from_le_bytes(header[i..i + 8].try_into().expect("8 bytes"));
    if u64_at(0) != salt {
        return None;
    }
    let len = u32::from_le_bytes(header[16..20].try_into().expect("4 bytes")) as usize;
    let crc = u32::from_le_bytes(header[20..24].try_into().expect("4 bytes"));
    let start = at + EDIT_HEADER_LEN;
    let payload = data.get(start..start.checked_add(len)?)?;
    let mut digest = crate::crc32c(&header[..20]);
    digest = crate::crc32c_append(digest, payload);
    (digest == crc).then_some((u64_at(8), payload))
}

/// The entry framing (kind, `kind_version`, `body_len`) of a CRC-valid format 8 snapshot body:
/// the first entry with an unknown kind or `kind_version`, or a derived entry (kind 4 or 5) with
/// an unknown `rep` or a kind 4 entry with an unknown `state`, if any: a newer binary may add a
/// representation or a derived state without a new kind, so these are unsupported too. Framing
/// errors are left to the full decode (corrupted).
fn unsupported_entry(body: &[u8]) -> Option<(u32, UnsupportedManifestReason)> {
    let mut r = Reader::new(body.get(FIXED_LEN - 4..)?);
    let count = r.u32().ok()?;
    for i in 0..count {
        let kind = r.u8().ok()?;
        let kind_version = r.u8().ok()?;
        let len = r.u32().ok()? as usize;
        let entry = r.bytes(len).ok()?;
        if let Some(reason) = unsupported_entry_kind(kind, kind_version, entry) {
            return Some((i, reason));
        }
    }
    None
}

/// Whether one entry (kind, `kind_version`, body) is a newer binary's (see
/// [`unsupported_entry`]); edits reuse it for the entries they carry.
pub(super) fn unsupported_entry_kind(
    kind: u8,
    kind_version: u8,
    entry: &[u8],
) -> Option<UnsupportedManifestReason> {
    if !(KIND_SYSTEM..=KIND_LAST).contains(&kind) {
        return Some(UnsupportedManifestReason::EntryKind(kind));
    }
    if kind_version != ENTRY_KIND_VERSION {
        return Some(UnsupportedManifestReason::EntryKindVersion { kind, kind_version });
    }
    if kind == KIND_DERIVED || kind == KIND_PERSISTED {
        // Body: `rep: u8 | id: u32 | ...`; kind 4 then `state: u8`.
        if let Some(&rep) = entry.first()
            && rep != REP_RETIRED_PROJECTION
            && RepKey::decode(rep, 0).is_err()
        {
            return Some(UnsupportedManifestReason::DerivedRep(rep));
        }
        if kind == KIND_DERIVED
            && let Some(&state) = entry.get(5)
            && state != DERIVED_STATE_REBUILD_REQUIRED
        {
            return Some(UnsupportedManifestReason::DerivedState(state));
        }
    }
    if kind == KIND_INDEX_SEGMENTS {
        // Body: `index: u32 | table: u32 | family: u8 | ...`.
        if let Some(&family) = entry.get(8)
            && IndexSegmentFamily::from_tag(family).is_none()
        {
            return Some(UnsupportedManifestReason::IndexSegmentsFamily(family));
        }
    }
    None
}

pub(super) fn put_file_ref(w: &mut Writer, f: &FileRef) {
    w.u64(f.id.0);
    w.u64(f.len);
    w.u32(f.footer_crc);
}

pub(super) fn get_file_ref(r: &mut Reader<'_>) -> std::result::Result<FileRef, CodecError> {
    Ok(FileRef {
        id: FileId(r.u64()?),
        len: r.u64()?,
        footer_crc: r.u32()?,
    })
}

fn put_key(w: &mut Writer, key: &[u8]) {
    w.len(key.len());
    w.raw(key);
}

fn get_key(r: &mut Reader<'_>) -> std::result::Result<Box<[u8]>, CodecError> {
    let n = r.count(1)?;
    Ok(r.bytes(n)?.into())
}

pub(super) fn put_run(w: &mut Writer, run: &RunRef) {
    put_file_ref(w, &run.file);
    w.u64(run.entries);
    w.u64(run.data_bytes);
    w.u64(run.min_ts.get());
    w.u64(run.max_ts.get());
    put_key(w, &run.min_key);
    put_key(w, &run.max_key);
}

pub(super) fn get_run(r: &mut Reader<'_>) -> std::result::Result<RunRef, CodecError> {
    Ok(RunRef {
        file: get_file_ref(r)?,
        entries: r.u64()?,
        data_bytes: r.u64()?,
        min_ts: Timestamp::new(r.u64()?),
        max_ts: Timestamp::new(r.u64()?),
        min_key: get_key(r)?,
        max_key: get_key(r)?,
    })
}

fn put_tree(w: &mut Writer, tree: &LsmTree) {
    w.u8(u8::try_from(tree.levels.len()).unwrap_or(u8::MAX));
    for level in &tree.levels {
        w.len(level.len());
        for run in level {
            put_run(w, run);
        }
    }
}

fn get_tree(
    r: &mut Reader<'_>,
    table: TableId,
    tree: LsmTreeKind,
) -> std::result::Result<LsmTree, ManifestError> {
    let level_count = usize::from(r.u8()?);
    if !(1..=MAX_LSM_LEVELS).contains(&level_count) {
        return Err(ManifestError::InvalidLevelCount {
            table: Some(table),
            tree: Some(tree),
            count: level_count,
        });
    }
    let mut levels = Vec::with_capacity(level_count);
    for _ in 0..level_count {
        let runs = r.count(MIN_RUN_REF_LEN)?;
        let mut level = Vec::with_capacity(runs);
        for _ in 0..runs {
            level.push(get_run(r)?);
        }
        levels.push(level);
    }
    Ok(LsmTree { levels })
}

/// One encoded entry: `kind | kind_version | body_len: u32 | body`.
pub(super) fn put_entry(w: &mut Writer, kind: u8, kind_version: u8, body: &[u8]) {
    w.u8(kind);
    w.u8(kind_version);
    w.len(body.len());
    w.raw(body);
}

/// A table component as one entry (kind 2 or 3; snapshots and `Replace` edits).
pub(super) fn put_component(w: &mut Writer, c: &TableComponent) {
    let mut body = Writer::new();
    let kind = match c {
        TableComponent::FullState(e) => {
            body.u32(e.table.get());
            body.u64(e.replay_from.get());
            body.u64(e.next_sequence);
            put_file_ref(
                &mut body,
                &e.file.unwrap_or(FileRef {
                    id: FileId(0),
                    len: 0,
                    footer_crc: 0,
                }),
            );
            KIND_FULL_STATE
        }
        TableComponent::Lsm(e) => {
            body.u32(e.table.get());
            body.u64(e.replay_from.get());
            body.u64(e.next_sequence);
            body.u64(e.live_bytes);
            put_tree(&mut body, &e.rows);
            // The index trees.
            body.u16(u16::try_from(e.indexes.len()).expect("index trees fit a u16"));
            for i in &e.indexes {
                body.u32(i.index.get());
                body.u8(i.state.tag());
                put_tree(&mut body, &i.tree);
            }
            KIND_LSM
        }
    };
    put_entry(w, kind, ENTRY_KIND_VERSION, &body.into_bytes());
}

/// The body of a kind 2 or 3 entry, consumed exactly.
pub(super) fn get_component(
    kind: u8,
    bytes: &[u8],
) -> std::result::Result<TableComponent, ManifestError> {
    let mut b = Reader::new(bytes);
    let table = TableId::new(b.u32()?);
    let replay_from = Timestamp::new(b.u64()?);
    let next_sequence = b.u64()?;
    let c = if kind == KIND_FULL_STATE {
        TableComponent::FullState(FullStateEntry {
            table,
            replay_from,
            next_sequence,
            file: Some(get_file_ref(&mut b)?),
        })
    } else {
        let live_bytes = b.u64()?;
        let rows = get_tree(&mut b, table, LsmTreeKind::Rows)?;
        let count = b.u16()?;
        let mut indexes: Vec<IndexTreeEntry> = Vec::new();
        for _ in 0..count {
            let index = IndexId::new(b.u32()?);
            let tag = b.u8()?;
            let state =
                IndexTreeState::from_tag(tag).ok_or(ManifestError::InvalidIndexTreeState {
                    table: Some(table),
                    index,
                    tag,
                })?;
            let tree = get_tree(&mut b, table, LsmTreeKind::Index(index))?;
            if indexes.last().is_some_and(|l| l.index >= index) {
                return Err(ManifestError::UnsortedIndexTrees(table));
            }
            indexes.push(IndexTreeEntry { index, state, tree });
        }
        TableComponent::Lsm(LsmEntry {
            table,
            replay_from,
            next_sequence,
            live_bytes,
            rows,
            indexes,
        })
    };
    b.finish().map_err(|err| ManifestError::BodyNotConsumed {
        entry: None,
        err,
        is_payload: false,
    })?;
    Ok(c)
}

/// A derived state as one entry (kind 4 or 5; snapshots and `Derived` edits).
pub(super) fn put_derived(w: &mut Writer, key: RepKey, state: &DerivedState) {
    let (rep, id) = key.encode();
    let mut body = Writer::new();
    body.u8(rep);
    body.u32(id);
    let kind = match state {
        DerivedState::RebuildRequired => {
            body.u8(DERIVED_STATE_REBUILD_REQUIRED);
            KIND_DERIVED
        }
        DerivedState::Persisted(e) => {
            body.u64(e.replay_from.get());
            put_file_ref(&mut body, &e.file);
            KIND_PERSISTED
        }
    };
    put_entry(w, kind, ENTRY_KIND_VERSION, &body.into_bytes());
}

/// The body of a kind 4 or 5 entry, consumed exactly.
pub(super) fn get_derived(
    kind: u8,
    bytes: &[u8],
) -> std::result::Result<(RepKey, DerivedState), ManifestError> {
    let mut b = Reader::new(bytes);
    let rep = b.u8()?;
    let id = b.u32()?;
    let state = if kind == KIND_DERIVED {
        match b.u8()? {
            DERIVED_STATE_REBUILD_REQUIRED => DerivedState::RebuildRequired,
            s => {
                return Err(ManifestError::Unsupported(
                    UnsupportedManifestReason::DerivedState(s),
                ));
            }
        }
    } else {
        DerivedState::Persisted(DerivedEntry {
            replay_from: Timestamp::new(b.u64()?),
            file: get_file_ref(&mut b)?,
        })
    };
    b.finish().map_err(|err| ManifestError::BodyNotConsumed {
        entry: None,
        err,
        is_payload: false,
    })?;
    Ok((RepKey::decode(rep, id)?, state))
}

fn tree_encoded_len(tree: &LsmTree) -> usize {
    1 + tree
        .levels
        .iter()
        .map(|level| {
            4 + level
                .iter()
                .map(|run| MIN_RUN_REF_LEN + run.min_key.len() + run.max_key.len())
                .sum::<usize>()
        })
        .sum::<usize>()
}

fn component_encoded_len(c: &TableComponent) -> usize {
    let body_len = match c {
        TableComponent::FullState(_) => 4 + 8 + 8 + super::FILE_REF_LEN,
        TableComponent::Lsm(e) => {
            4 + 8
                + 8
                + 8
                + tree_encoded_len(&e.rows)
                + 2
                + e.indexes
                    .iter()
                    .map(|i| 4 + 1 + tree_encoded_len(&i.tree))
                    .sum::<usize>()
        }
    };
    6 + body_len
}

pub(super) fn put_segment_ref(w: &mut Writer, s: &IndexSegmentRef) {
    put_file_ref(w, &s.file);
    w.u8(u8::from(s.is_base));
    w.u64(s.min_ts.get());
    w.u64(s.max_ts.get());
    w.u64(s.row_count);
}

pub(super) fn get_segment_ref(
    r: &mut Reader<'_>,
) -> std::result::Result<IndexSegmentRef, ManifestError> {
    let file = get_file_ref(r)?;
    let is_base = match r.u8()? {
        0 => false,
        1 => true,
        b => {
            return Err(ManifestError::InvalidFlagByte {
                what: "segment ref: invalid is_base",
                value: b,
            });
        }
    };
    let min_ts = Timestamp::new(r.u64()?);
    let max_ts = Timestamp::new(r.u64()?);
    let row_count = r.u64()?;
    Ok(IndexSegmentRef {
        file,
        is_base,
        min_ts,
        max_ts,
        row_count,
    })
}

pub(super) fn put_index_segments(w: &mut Writer, entry: &IndexSegmentsEntry) {
    let mut body = Writer::new();
    body.u32(entry.index.get());
    body.u32(entry.table.get());
    body.u8(entry.family.tag());
    body.u64(entry.replay_from.get());
    match &entry.base {
        Some(base) => {
            body.u8(1);
            put_segment_ref(&mut body, base);
        }
        None => body.u8(0),
    }
    body.len(entry.deltas.len());
    for d in &entry.deltas {
        put_segment_ref(&mut body, d);
    }
    put_entry(
        w,
        KIND_INDEX_SEGMENTS,
        ENTRY_KIND_VERSION,
        &body.into_bytes(),
    );
}

pub(super) fn get_index_segments(
    bytes: &[u8],
) -> std::result::Result<IndexSegmentsEntry, ManifestError> {
    let mut b = Reader::new(bytes);
    let index = IndexId::new(b.u32()?);
    let table = TableId::new(b.u32()?);
    let family_tag = b.u8()?;
    let family = IndexSegmentFamily::from_tag(family_tag).ok_or(ManifestError::Unsupported(
        UnsupportedManifestReason::IndexSegmentsFamily(family_tag),
    ))?;
    let replay_from = Timestamp::new(b.u64()?);
    let has_base = match b.u8()? {
        0 => false,
        1 => true,
        tag => {
            return Err(ManifestError::InvalidFlagByte {
                what: "index segments entry: invalid has_base",
                value: tag,
            });
        }
    };
    let base = if has_base {
        Some(get_segment_ref(&mut b)?)
    } else {
        None
    };
    let n = b.count(INDEX_SEGMENT_REF_LEN)?;
    let mut deltas = Vec::with_capacity(n);
    for _ in 0..n {
        deltas.push(get_segment_ref(&mut b)?);
    }
    b.finish().map_err(|err| ManifestError::BodyNotConsumed {
        entry: None,
        err,
        is_payload: false,
    })?;
    Ok(IndexSegmentsEntry {
        index,
        table,
        family,
        replay_from,
        base,
        deltas,
    })
}

fn index_segments_encoded_len(entry: &IndexSegmentsEntry) -> usize {
    let body_len = 4
        + 4
        + 1
        + 8
        + 1
        + usize::from(entry.base.is_some()) * INDEX_SEGMENT_REF_LEN
        + 4
        + entry.deltas.len() * INDEX_SEGMENT_REF_LEN;
    6 + body_len
}

fn derived_encoded_len(state: &DerivedState) -> usize {
    let body_len = match state {
        DerivedState::RebuildRequired => 1 + 4 + 1,
        DerivedState::Persisted(_) => 1 + 4 + 8 + super::FILE_REF_LEN,
    };
    6 + body_len
}

pub(super) fn put_blob_entry(w: &mut Writer, b: &BlobEntry) {
    w.u32(b.table.get());
    put_file_ref(w, &b.file);
    w.u64(b.created_ts.get());
}

pub(super) fn get_blob_entry(r: &mut Reader<'_>) -> std::result::Result<BlobEntry, CodecError> {
    Ok(BlobEntry {
        table: TableId::new(r.u32()?),
        file: get_file_ref(r)?,
        created_ts: Timestamp::new(r.u64()?),
    })
}

fn put_blobs_section(w: &mut Writer, blobs: &BTreeMap<FileId, BlobEntry>) {
    let mut body = Writer::with_capacity(4 + blobs.len() * BLOB_ENTRY_LEN);
    body.len(blobs.len());
    for entry in blobs.values() {
        put_blob_entry(&mut body, entry);
    }
    put_entry(w, KIND_BLOBS, ENTRY_KIND_VERSION, &body.into_bytes());
}

fn get_blobs_section(
    bytes: &[u8],
) -> std::result::Result<BTreeMap<FileId, BlobEntry>, ManifestError> {
    let mut b = Reader::new(bytes);
    let n = b.count(BLOB_ENTRY_LEN)?;
    let mut out = BTreeMap::new();
    for _ in 0..n {
        let entry = get_blob_entry(&mut b)?;
        if out
            .last_key_value()
            .is_some_and(|(&k, _)| k >= entry.file.id)
        {
            return Err(ManifestError::UnsortedBlobEntries(entry.file.id));
        }
        out.insert(entry.file.id, entry);
    }
    b.finish().map_err(|err| ManifestError::BodyNotConsumed {
        entry: None,
        err,
        is_payload: false,
    })?;
    Ok(out)
}

fn blobs_encoded_len(blobs: &BTreeMap<FileId, BlobEntry>) -> usize {
    if blobs.is_empty() {
        0
    } else {
        6 + 4 + blobs.len() * BLOB_ENTRY_LEN
    }
}

impl ManifestV2 {
    /// Exact byte length of [`ManifestV2::encode`] (snapshot frame header, entries, and
    /// trailing CRC32C) without allocating a snapshot buffer (`ADR-0036`).
    pub fn encoded_len(&self) -> usize {
        let system_entry = 6 + 8 + super::FILE_REF_LEN;
        let tables_len: usize = self.tables.values().map(component_encoded_len).sum();
        let derived_len: usize = self.derived.values().map(derived_encoded_len).sum();
        let segs_len: usize = self
            .index_segments
            .values()
            .map(index_segments_encoded_len)
            .sum();
        let blobs_len = blobs_encoded_len(&self.blobs);
        FIXED_LEN + system_entry + tables_len + derived_len + segs_len + blobs_len + 4
    }

    /// The snapshot frame without any rule check: magic, salt, format 2's body, CRC32C over
    /// all of it.
    pub(super) fn serialize(&self, salt: u64) -> Vec<u8> {
        let mut w = Writer::new();
        w.raw(&MANIFEST_V10_MAGIC);
        w.u64(salt);
        w.u64(self.n);
        w.u64(self.checkpoint_ts.get());
        w.u64(self.next_file_id.0);
        let blob_entries = usize::from(!self.blobs.is_empty());
        w.len(
            1 + self.tables.len() + self.derived.len() + self.index_segments.len() + blob_entries,
        );
        let mut body = Writer::new();
        body.u64(self.system.replay_from.get());
        put_file_ref(
            &mut body,
            &self.system.file.unwrap_or(FileRef {
                id: FileId(0),
                len: 0,
                footer_crc: 0,
            }),
        );
        put_entry(&mut w, KIND_SYSTEM, ENTRY_KIND_VERSION, &body.into_bytes());
        for c in self.tables.values() {
            put_component(&mut w, c);
        }
        for (key, state) in &self.derived {
            put_derived(&mut w, *key, state);
        }
        for entry in self.index_segments.values() {
            put_index_segments(&mut w, entry);
        }
        if !self.blobs.is_empty() {
            put_blobs_section(&mut w, &self.blobs);
        }
        seal(w)
    }

    /// Decodes a CRC-valid snapshot frame without its CRC (from the magic on), with its rules.
    fn decode_body(name: &str, body: &[u8]) -> std::result::Result<Self, ManifestError> {
        let mut r = Reader::new(body);
        if r.bytes(8)? != MANIFEST_V10_MAGIC {
            return Err(ManifestError::Codec(CodecError::BadMagic { what: "magic" }));
        }
        let _salt = r.u64()?;
        let n = r.u64()?;
        let expected_n = parse_manifest_name(name);
        if expected_n != Some(n) {
            return Err(ManifestError::NumberMismatch {
                found: n,
                expected: expected_n,
            });
        }
        let checkpoint_ts = Timestamp::new(r.u64()?);
        let next_file_id = FileId(r.u64()?);
        let entry_count = r.u32()?;
        let mut system = None;
        let mut tables: BTreeMap<TableId, TableComponent> = BTreeMap::new();
        let mut derived: BTreeMap<RepKey, DerivedState> = BTreeMap::new();
        let mut index_segments: BTreeMap<IndexId, IndexSegmentsEntry> = BTreeMap::new();
        let mut blobs: BTreeMap<FileId, BlobEntry> = BTreeMap::new();
        let mut seen_blobs = false;
        for i in 0..entry_count {
            let at_codec = |err: CodecError| ManifestError::EntryCodec { index: i, err };
            let kind = r.u8().map_err(at_codec)?;
            let kind_version = r.u8().map_err(at_codec)?;
            let len = r.u32().map_err(at_codec)? as usize;
            let bytes = r.bytes(len).map_err(|_| ManifestError::EntryAt {
                index: i,
                reason: "body_len exceeds the manifest",
            })?;
            if !(KIND_SYSTEM..=KIND_LAST).contains(&kind) {
                return Err(ManifestError::Unsupported(
                    UnsupportedManifestReason::EntryKind(kind),
                ));
            }
            if kind_version != ENTRY_KIND_VERSION {
                return Err(ManifestError::Unsupported(
                    UnsupportedManifestReason::EntryKindVersion { kind, kind_version },
                ));
            }
            let with_entry = |err: ManifestError| err.at_entry(i);
            match kind {
                KIND_SYSTEM => {
                    if system.is_some() {
                        return Err(ManifestError::EntryAt {
                            index: i,
                            reason: "more than one system entry",
                        });
                    }
                    if i != 0 {
                        return Err(ManifestError::EntryAt {
                            index: i,
                            reason: "system entry not first",
                        });
                    }
                    let mut b = Reader::new(bytes);
                    let replay_from = Timestamp::new(b.u64().map_err(at_codec)?);
                    let file = get_file_ref(&mut b).map_err(at_codec)?;
                    b.finish().map_err(|err| ManifestError::BodyNotConsumed {
                        entry: Some(i),
                        err,
                        is_payload: false,
                    })?;
                    system = Some(SystemEntry {
                        replay_from,
                        file: Some(file),
                    });
                }
                KIND_FULL_STATE | KIND_LSM => {
                    let c = get_component(kind, bytes).map_err(with_entry)?;
                    let table = c.table();
                    if system.is_none() {
                        return Err(ManifestError::EntryAt {
                            index: i,
                            reason: "system entry not first",
                        });
                    }
                    if !derived.is_empty() || !index_segments.is_empty() || seen_blobs {
                        return Err(ManifestError::EntryAt {
                            index: i,
                            reason: "table entry after a derived entry",
                        });
                    }
                    if tables.last_key_value().is_some_and(|(&t, _)| t >= table) {
                        return Err(ManifestError::EntryOrder {
                            index: i,
                            reason: "table entries not strictly ascending by table id",
                            id: u64::from(table.get()),
                        });
                    }
                    tables.insert(table, c);
                }
                KIND_DERIVED | KIND_PERSISTED => {
                    let (key, state) = get_derived(kind, bytes).map_err(with_entry)?;
                    if system.is_none() {
                        return Err(ManifestError::EntryAt {
                            index: i,
                            reason: "system entry not first",
                        });
                    }
                    if !index_segments.is_empty() || seen_blobs {
                        return Err(ManifestError::EntryAt {
                            index: i,
                            reason: "derived entry after an index segments entry",
                        });
                    }
                    if derived.last_key_value().is_some_and(|(&k, _)| k >= key) {
                        let RepKey::Index(id) = key;
                        return Err(ManifestError::EntryOrder {
                            index: i,
                            reason: "derived entries not strictly ascending by (rep, id)",
                            id: u64::from(id.get()),
                        });
                    }
                    derived.insert(key, state);
                }
                KIND_INDEX_SEGMENTS => {
                    let entry = get_index_segments(bytes).map_err(with_entry)?;
                    if system.is_none() {
                        return Err(ManifestError::EntryAt {
                            index: i,
                            reason: "system entry not first",
                        });
                    }
                    if seen_blobs {
                        return Err(ManifestError::EntryAt {
                            index: i,
                            reason: "index segments entry after blobs entry",
                        });
                    }
                    let idx = entry.index;
                    if index_segments
                        .last_key_value()
                        .is_some_and(|(&k, _)| k >= idx)
                    {
                        return Err(ManifestError::EntryOrder {
                            index: i,
                            reason: "index segments entries not strictly ascending by index id",
                            id: u64::from(idx.get()),
                        });
                    }
                    index_segments.insert(idx, entry);
                }
                KIND_BLOBS => {
                    if system.is_none() {
                        return Err(ManifestError::EntryAt {
                            index: i,
                            reason: "system entry not first",
                        });
                    }
                    if seen_blobs {
                        return Err(ManifestError::EntryAt {
                            index: i,
                            reason: "more than one blobs entry",
                        });
                    }
                    blobs = get_blobs_section(bytes).map_err(with_entry)?;
                    seen_blobs = true;
                }
                _ => unreachable!("checked KIND_SYSTEM..=KIND_LAST above"),
            }
        }
        if r.remaining() != 0 {
            return Err(ManifestError::TrailingAfterEntries(r.remaining()));
        }
        let system = system.ok_or(ManifestError::Static("system entry missing"))?;
        let m = ManifestV2 {
            n,
            checkpoint_ts,
            next_file_id,
            system,
            tables,
            derived,
            index_segments,
            blobs,
        };
        m.validate()?;
        Ok(m)
    }
}
