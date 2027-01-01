//! Manifest edits (format 8's edit frames; ADR-0036 decisions 1 and 4): [`ManifestEdit`] and
//! [`EditOp`], their payload codec and their apply rules.
//! Payload version 1 ([`EDIT_PAYLOAD_VERSION`]) names both: the bytes below **and** what each op
//! does to a manifest. Goldens pin both (`edit_tests.rs`); changing either is a new payload
//! version.
//!
//! ```text
//! payload     version u8 (1) | op_count u32 | op*
//! op          tag u8, then
//!   1 Checkpoint    checkpoint_ts u64 | system FileRef
//!   2 Table         table u32 | sub-tag u8, then
//!     1 Replace           entry (kind 2 or 3 | kind_version | body_len u32 | body), as a snapshot's
//!     2 RaiseReplayFrom   ts u64 | next_sequence u64
//!     3 AddL0Runs         count u32 | (tree | RunRef)* | index count u16 | (index u32 | state u8)*
//!                         | ts u64 | next_sequence u64 | live_bytes u64
//!     4 InstallBackfill   index u32 | count u32 | RunRef*
//!     5 ApplyLevelEdit    tree | removed count u32 | (level u8 | file id u64)* | level u8
//!                         | added count u32 | RunRef*
//!   3 RemoveTable   table u32
//!   4 Derived       0 (removed) | rep u8 | id u32
//!                   1 (set)     | entry (kind 4 or 5 | kind_version | body_len u32 | body)
//!   5 NextFileId    next u64
//! tree        1 rows | 2 keys | 3 index, then index u32
//! RunRef      as a snapshot's (FileRef, entries, data_bytes, min_ts, max_ts, min_key, max_key)
//! ```
//!
//! A frame is `salt u64 | seq u64 | len u32 | crc32c u32 | payload`, the CRC over everything
//! before it and the payload ([`edit_frame`]).

use rizzdb_core::{IndexId, TableId, Timestamp};

use super::{
    BLOB_ENTRY_LEN, BlobEntry, ComponentEdit, DerivedState, EDIT_HEADER_LEN, EDIT_PAYLOAD_VERSION,
    EditDecodeError, IndexSegmentFamily, IndexSegmentsEdit, IndexSegmentsEntry, IndexTreeState,
    KIND_DERIVED, KIND_FULL_STATE, KIND_INDEX_SEGMENTS, KIND_LSM, KIND_PERSISTED, LsmTreeKind,
    MAX_MANIFEST_LEN, ManifestError, ManifestOpFailure, ManifestV2, RepKey, SystemEntry,
    UnsupportedManifestReason, get_blob_entry, get_component, get_derived, get_file_ref,
    get_index_segments, get_run, get_segment_ref, put_blob_entry, put_component, put_derived,
    put_file_ref, put_index_segments, put_run, put_segment_ref, unsupported_entry_kind,
};
use crate::codec::{CodecError, Reader, Writer};
use crate::files::{FileId, FileRef};

const OP_CHECKPOINT: u8 = 1;
const OP_TABLE: u8 = 2;
const OP_REMOVE_TABLE: u8 = 3;
const OP_DERIVED: u8 = 4;
const OP_NEXT_FILE_ID: u8 = 5;
const OP_INDEX_SEGMENTS: u8 = 6;
const OP_ADD_BLOBS: u8 = 7;
const OP_REMOVE_BLOBS: u8 = 8;

const SUB_REPLACE: u8 = 1;
const SUB_RAISE_REPLAY_FROM: u8 = 2;
const SUB_ADD_L0_RUNS: u8 = 3;
const SUB_INSTALL_BACKFILL: u8 = 4;
const SUB_APPLY_LEVEL_EDIT: u8 = 5;

const SEG_SET: u8 = 1;
const SEG_FLUSH: u8 = 2;
const SEG_MERGE: u8 = 3;
const SEG_RAISE_REPLAY_FROM: u8 = 4;
const SEG_REMOVE: u8 = 5;

const DERIVED_REMOVED: u8 = 0;
const DERIVED_SET: u8 = 1;

const TREE_ROWS: u8 = 1;
// Tag 2 (`TREE_KEYS`) retired by ADR-0090.
const TREE_INDEX: u8 = 3;

/// Smallest encoded `RunRef` (see `MIN_RUN_REF_LEN` of the snapshot codec).
const MIN_RUN_REF_LEN: usize = 20 + 4 * 8 + 2 * 4;

/// One atomic change of the manifest: every op applies, or the record is not installed
/// (ADR-0036 decision 1).
///
/// Invariant: applying a durable edit to the manifest it was validated against yields a
/// manifest that satisfies every rule of [`ManifestV2::decode_checked`] (README invariant 3:
/// a recovered manifest names exactly the durable state its installs acknowledged).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ManifestEdit {
    /// The ops, applied in order.
    pub ops: Vec<EditOp>,
}

/// One op of a [`ManifestEdit`]; its apply rules are part of payload version 1
/// ([`ManifestEdit::apply_to`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditOp {
    /// A checkpoint: `checkpoint_ts` (not below the current) and the new system file.
    Checkpoint {
        /// The new `checkpoint_ts`, also the system entry's `replay_from`.
        checkpoint_ts: Timestamp,
        /// The new system file.
        system: FileRef,
    },
    /// One table's entry changed by a [`ComponentEdit`], or created by
    /// [`ComponentEdit::Replace`].
    Table {
        /// The table.
        table: TableId,
        /// The change, with [`ComponentEdit::apply`]'s rules.
        edit: ComponentEdit,
    },
    /// A dropped table's entry removed.
    RemoveTable {
        /// The table.
        table: TableId,
    },
    /// A derived entry set (`Some`) or removed (`None`).
    Derived {
        /// The representation.
        key: RepKey,
        /// The new state, or `None` to remove the entry.
        state: Option<DerivedState>,
    },
    /// The id lease raised (docs/internals/storage-and-wal.md).
    NextFileId {
        /// The new `next_file_id`.
        next: FileId,
    },
    /// A segmented derived index's manifest entry changed (`ADR-0083`).
    IndexSegments {
        /// The index.
        index: IndexId,
        /// The segment edit.
        edit: IndexSegmentsEdit,
    },
    /// Registers new immutable out-of-row `.blb` files (`ADR-0089`).
    AddBlobs {
        /// New blob entries (distinct ids, none already present).
        blobs: Vec<BlobEntry>,
    },
    /// Unregisters dead out-of-row `.blb` files after compaction/GC (`ADR-0089`).
    RemoveBlobs {
        /// Blob file ids to remove (each must currently be present).
        ids: Vec<FileId>,
    },
}

impl ManifestEdit {
    /// An edit of `ops`.
    pub fn new(ops: Vec<EditOp>) -> Self {
        Self { ops }
    }

    /// The payload of payload version 1 (see the module documentation). A level above 255
    /// is written as 255 (no manifest has such a level; the apply rules refuse it).
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.u8(EDIT_PAYLOAD_VERSION);
        w.len(self.ops.len());
        for op in &self.ops {
            put_op(&mut w, op);
        }
        w.into_bytes()
    }

    /// Decodes a payload, consumed exactly.
    ///
    /// # Errors
    ///
    /// [`super::EditDecodeErrorKind::Unsupported`] for a newer binary's payload,
    /// [`super::EditDecodeErrorKind::Invalid`] for a malformed one.
    pub fn decode(payload: &[u8]) -> std::result::Result<Self, EditDecodeError> {
        let mut r = Reader::new(payload);
        let version = r.u8()?;
        if version != EDIT_PAYLOAD_VERSION {
            return Err(EditDecodeError::unsupported(
                UnsupportedManifestReason::PayloadVersion(version),
            ));
        }
        // Each op is at least its tag and one more byte.
        let count = r.count(2)?;
        let mut ops = Vec::with_capacity(count);
        for i in 0..count {
            let op = get_op(&mut r).map_err(|e| e.with_op(i))?;
            ops.push(op);
        }
        r.finish().map_err(|err| {
            EditDecodeError::invalid(ManifestError::BodyNotConsumed {
                entry: None,
                err,
                is_payload: true,
            })
        })?;
        Ok(Self { ops })
    }

    /// Applies the ops in order to `m`, each by payload version 1's rules (ADR-0036 decision
    /// 1); later ops see the earlier ones' results:
    /// - `Checkpoint`: `checkpoint_ts` not below `m`'s, else an error; sets `checkpoint_ts`,
    ///   the system entry's `replay_from` to it and its file;
    /// - `Table`: the entry becomes [`ComponentEdit::apply`]'s result on the current entry
    ///   (`None` if the table has none), with every rule of that function (`Replace` sets or
    ///   creates; `RaiseReplayFrom` takes both maxima; `AddL0Runs` skips named runs, puts the
    ///   others at the front of level 0 oldest first, and moves `replay_from`,
    ///   `next_sequence`, `live_bytes` and the index states only at or above `replay_from`,
    ///   where below it every run must be skipped; `InstallBackfill` sets the index tree's last
    ///   level and `Backfilled`; `ApplyLevelEdit` removes and adds runs, a stale removal being
    ///   an error) and its component and level-shape checks;
    /// - `RemoveTable`: removes the entry, an error if there is none;
    /// - `Derived`: `Some` sets the entry (creating it), `None` removes it, an error if there is
    ///   none;
    /// - `NextFileId`: sets `next_file_id`, an error if that lowers it.
    ///
    /// The manifest-wide rules ([`ManifestV2::check`]: ids below `next_file_id` and referenced
    /// once, derived points at most `checkpoint_ts`) are not checked here: recovery checks them
    /// once after the last edit, an install on its result.
    ///
    /// # Errors
    ///
    /// The first op that does not apply, naming it. `m` is then partly changed (recovery
    /// fails; an install applies to a copy or validates first).
    pub fn apply_to(&self, m: &mut ManifestV2) -> std::result::Result<(), ManifestError> {
        for (i, op) in self.ops.iter().enumerate() {
            apply_op(op, m).map_err(|e| e.at_op(i))?;
        }
        Ok(())
    }
}

impl ManifestEdit {
    /// [`ManifestEdit::apply_to`], keeping what it replaced (an install validates the applied edit
    /// in place, O(edit), and undoes it if a check fails). On an error `m` is restored before it
    /// is returned.
    ///
    /// # Errors
    ///
    /// As [`ManifestEdit::apply_to`]; `m` is unchanged then.
    pub fn apply_undoable(
        &self,
        m: &mut ManifestV2,
    ) -> std::result::Result<EditUndo, ManifestError> {
        let mut undo = EditUndo::default();
        for (i, op) in self.ops.iter().enumerate() {
            undo.save(op, m);
            if let Err(e) = apply_op(op, m) {
                undo.restore(m);
                return Err(e.at_op(i));
            }
        }
        Ok(undo)
    }
}

/// What an applied edit replaced: each touched part's value before the edit (the system entry
/// and `checkpoint_ts`, `next_file_id`, table, derived, index-segment, and blob entries, `None`
/// for one the edit created). [`EditUndo::restore`] puts them back.
#[derive(Clone, Debug, Default)]
pub struct EditUndo {
    checkpoint: Option<(Timestamp, SystemEntry)>,
    next_file_id: Option<FileId>,
    tables: Vec<(TableId, Option<super::TableComponent>)>,
    derived: Vec<(RepKey, Option<DerivedState>)>,
    index_segments: Vec<(IndexId, Option<IndexSegmentsEntry>)>,
    blobs: Vec<(FileId, Option<BlobEntry>)>,
}

impl EditUndo {
    fn save(&mut self, op: &EditOp, m: &ManifestV2) {
        match op {
            EditOp::Checkpoint { .. } => {
                if self.checkpoint.is_none() {
                    self.checkpoint = Some((m.checkpoint_ts, m.system));
                }
            }
            EditOp::Table { table, .. } | EditOp::RemoveTable { table } => {
                if !self.tables.iter().any(|(t, _)| t == table) {
                    self.tables.push((*table, m.tables.get(table).cloned()));
                }
            }
            EditOp::Derived { key, .. } => {
                if !self.derived.iter().any(|(k, _)| k == key) {
                    self.derived.push((*key, m.derived.get(key).copied()));
                }
            }
            EditOp::NextFileId { .. } => {
                if self.next_file_id.is_none() {
                    self.next_file_id = Some(m.next_file_id);
                }
            }
            EditOp::IndexSegments { index, .. } => {
                if !self.index_segments.iter().any(|(i, _)| i == index) {
                    self.index_segments
                        .push((*index, m.index_segments.get(index).cloned()));
                }
            }
            EditOp::AddBlobs { blobs } => {
                for entry in blobs {
                    let id = entry.file.id;
                    if !self.blobs.iter().any(|(fid, _)| *fid == id) {
                        self.blobs.push((id, m.blobs.get(&id).copied()));
                    }
                }
            }
            EditOp::RemoveBlobs { ids } => {
                for &id in ids {
                    if !self.blobs.iter().any(|(fid, _)| *fid == id) {
                        self.blobs.push((id, m.blobs.get(&id).copied()));
                    }
                }
            }
        }
    }

    /// Restores every part the edit touched.
    pub fn restore(self, m: &mut ManifestV2) {
        if let Some((ts, system)) = self.checkpoint {
            m.checkpoint_ts = ts;
            m.system = system;
        }
        if let Some(next) = self.next_file_id {
            m.next_file_id = next;
        }
        for (t, c) in self.tables {
            match c {
                Some(c) => m.tables.insert(t, c),
                None => m.tables.remove(&t),
            };
        }
        for (k, d) in self.derived {
            match d {
                Some(d) => m.derived.insert(k, d),
                None => m.derived.remove(&k),
            };
        }
        for (i, s) in self.index_segments {
            match s {
                Some(s) => m.index_segments.insert(i, s),
                None => m.index_segments.remove(&i),
            };
        }
        for (id, b) in self.blobs {
            match b {
                Some(b) => m.blobs.insert(id, b),
                None => m.blobs.remove(&id),
            };
        }
    }

    /// The files the touched parts referenced before the edit, with their kinds.
    pub fn files_before(&self) -> Vec<(crate::files::FileKind, FileRef)> {
        let mut files = Vec::new();
        if let Some((_, system)) = &self.checkpoint {
            files.extend(system.file.map(|f| (crate::files::FileKind::System, f)));
        }
        for c in self.tables.iter().filter_map(|(_, c)| c.as_ref()) {
            files.extend(c.files());
        }
        for (k, d) in &self.derived {
            if let Some(e) = d.as_ref().and_then(DerivedState::persisted) {
                files.push((k.file_kind(), e.file));
            }
        }
        for s in self.index_segments.iter().filter_map(|(_, s)| s.as_ref()) {
            files.extend(s.files());
        }
        for b in self.blobs.iter().filter_map(|(_, b)| b.as_ref()) {
            files.push((crate::files::FileKind::Blob, b.file));
        }
        files
    }

    /// The files the touched parts of `m` reference now, with their kinds.
    pub fn files_after(&self, m: &ManifestV2) -> Vec<(crate::files::FileKind, FileRef)> {
        let mut files = Vec::new();
        if self.checkpoint.is_some() {
            files.extend(m.system.file.map(|f| (crate::files::FileKind::System, f)));
        }
        for (t, _) in &self.tables {
            if let Some(c) = m.tables.get(t) {
                files.extend(c.files());
            }
        }
        for (k, _) in &self.derived {
            if let Some(e) = m.derived.get(k).and_then(DerivedState::persisted) {
                files.push((k.file_kind(), e.file));
            }
        }
        for (i, _) in &self.index_segments {
            if let Some(s) = m.index_segments.get(i) {
                files.extend(s.files());
            }
        }
        for (id, _) in &self.blobs {
            if let Some(b) = m.blobs.get(id) {
                files.push((crate::files::FileKind::Blob, b.file));
            }
        }
        files
    }

    /// The derived entries the edit touched.
    pub fn touched_derived(&self) -> impl Iterator<Item = RepKey> + '_ {
        self.derived.iter().map(|(k, _)| *k)
    }
}

fn apply_op(op: &EditOp, m: &mut ManifestV2) -> std::result::Result<(), ManifestError> {
    match op {
        EditOp::Checkpoint {
            checkpoint_ts,
            system,
        } => {
            if *checkpoint_ts < m.checkpoint_ts {
                return Err(ManifestError::CheckpointTsRegression {
                    found: *checkpoint_ts,
                    current: m.checkpoint_ts,
                });
            }
            m.checkpoint_ts = *checkpoint_ts;
            m.system = SystemEntry {
                replay_from: *checkpoint_ts,
                file: Some(*system),
            };
        }
        EditOp::Table { table, edit } => {
            let next = edit.apply(*table, m.tables.get(table))?;
            m.tables.insert(*table, next);
        }
        EditOp::RemoveTable { table } => {
            m.tables.remove(table).ok_or(ManifestError::OpFailed {
                op: 0,
                kind: ManifestOpFailure::RemoveMissingTable(*table),
            })?;
        }
        EditOp::Derived { key, state } => match state {
            Some(s) => {
                m.derived.insert(*key, *s);
            }
            None => {
                let RepKey::Index(id) = *key;
                m.derived.remove(key).ok_or(ManifestError::OpFailed {
                    op: 0,
                    kind: ManifestOpFailure::RemoveMissingDerived(id),
                })?;
            }
        },
        EditOp::NextFileId { next } => {
            if *next < m.next_file_id {
                return Err(ManifestError::NextFileIdRegression {
                    found: *next,
                    current: m.next_file_id,
                });
            }
            m.next_file_id = *next;
        }
        EditOp::IndexSegments { index, edit } => apply_index_segments(*index, edit, m)?,
        EditOp::AddBlobs { blobs } => {
            if blobs.is_empty() {
                return Err(ManifestError::Static("AddBlobs without entries"));
            }
            for entry in blobs {
                if entry.file.id == FileId(0) {
                    return Err(ManifestError::Static("AddBlobs file id 0 is invalid"));
                }
                if m.blobs.contains_key(&entry.file.id) {
                    return Err(ManifestError::OpFailed {
                        op: 0,
                        kind: ManifestOpFailure::DuplicateBlobFileId(entry.file.id),
                    });
                }
                m.blobs.insert(entry.file.id, *entry);
            }
        }
        EditOp::RemoveBlobs { ids } => {
            if ids.is_empty() {
                return Err(ManifestError::Static("RemoveBlobs without ids"));
            }
            for &id in ids {
                if m.blobs.remove(&id).is_none() {
                    return Err(ManifestError::OpFailed {
                        op: 0,
                        kind: ManifestOpFailure::UnknownBlobFileId(id),
                    });
                }
            }
        }
    }
    Ok(())
}

fn apply_index_segments(
    index: IndexId,
    edit: &IndexSegmentsEdit,
    m: &mut ManifestV2,
) -> std::result::Result<(), ManifestError> {
    match edit {
        IndexSegmentsEdit::Set(entry) => {
            if entry.index != index {
                return Err(ManifestError::IndexSegmentsRule {
                    index,
                    file_id: None,
                    reason: "IndexSegments::Set entry index mismatch",
                });
            }
            entry.check()?;
            m.index_segments.insert(index, entry.clone());
        }
        IndexSegmentsEdit::Flush {
            table,
            family,
            segment,
            replay_from,
        } => {
            let mut next = match m.index_segments.get(&index) {
                Some(cur) => {
                    if cur.table != *table || cur.family != *family {
                        return Err(ManifestError::IndexSegmentsRule {
                            index,
                            file_id: None,
                            reason: "IndexSegments::Flush table/family mismatch",
                        });
                    }
                    cur.clone()
                }
                None => IndexSegmentsEntry {
                    index,
                    table: *table,
                    family: *family,
                    replay_from: Timestamp::ZERO,
                    base: None,
                    deltas: Vec::new(),
                },
            };
            if segment.is_base {
                if next.base.is_some() {
                    return Err(ManifestError::IndexSegmentsRule {
                        index,
                        file_id: None,
                        reason: "IndexSegments::Flush base segment already present",
                    });
                }
                next.base = Some(*segment);
            } else {
                next.deltas.push(*segment);
            }
            next.replay_from = next.replay_from.max(*replay_from);
            next.check()?;
            m.index_segments.insert(index, next);
        }
        IndexSegmentsEdit::Merge { removed, added } => {
            let mut next =
                m.index_segments
                    .get(&index)
                    .cloned()
                    .ok_or(ManifestError::IndexSegmentsRule {
                        index,
                        file_id: None,
                        reason: "IndexSegments::Merge of missing index",
                    })?;
            for &id in removed {
                if next.base.is_some_and(|b| b.file.id == id) {
                    next.base = None;
                } else if let Some(pos) = next.deltas.iter().position(|d| d.file.id == id) {
                    next.deltas.remove(pos);
                } else {
                    return Err(ManifestError::IndexSegmentsRule {
                        index,
                        file_id: Some(id),
                        reason: "IndexSegments::Merge removed segment not present",
                    });
                }
            }
            if added.is_base {
                if next.base.is_some() {
                    return Err(ManifestError::IndexSegmentsRule {
                        index,
                        file_id: None,
                        reason: "IndexSegments::Merge adding base while base still present",
                    });
                }
                next.base = Some(*added);
            } else {
                let pos = next.deltas.partition_point(|d| d.min_ts < added.min_ts);
                next.deltas.insert(pos, *added);
            }
            next.check()?;
            m.index_segments.insert(index, next);
        }
        IndexSegmentsEdit::RaiseReplayFrom { replay_from } => {
            let mut next =
                m.index_segments
                    .get(&index)
                    .cloned()
                    .ok_or(ManifestError::IndexSegmentsRule {
                        index,
                        file_id: None,
                        reason: "IndexSegments::RaiseReplayFrom of missing index",
                    })?;
            next.replay_from = next.replay_from.max(*replay_from);
            next.check()?;
            m.index_segments.insert(index, next);
        }
        IndexSegmentsEdit::Remove => {
            m.index_segments
                .remove(&index)
                .ok_or(ManifestError::IndexSegmentsRule {
                    index,
                    file_id: None,
                    reason: "IndexSegments::Remove of missing index",
                })?;
        }
    }
    Ok(())
}

/// One edit frame of a format 8 file: `salt | seq | len | crc32c | payload` (ADR-0036 decision
/// 1). `seq` counts from 1 within the file.
///
/// # Errors
///
/// The payload is above [`MAX_MANIFEST_LEN`].
pub fn edit_frame(
    salt: u64,
    seq: u64,
    edit: &ManifestEdit,
) -> std::result::Result<Vec<u8>, ManifestError> {
    let payload = edit.encode();
    if payload.len() > MAX_MANIFEST_LEN {
        return Err(ManifestError::Oversized {
            what: "edit payload",
            len: payload.len(),
        });
    }
    let mut w = Writer::new();
    w.u64(salt);
    w.u64(seq);
    w.len(payload.len());
    let mut frame = w.into_bytes();
    let crc = crate::crc32c_append(crate::crc32c(&frame), &payload);
    frame.extend_from_slice(&crc.to_le_bytes());
    frame.extend_from_slice(&payload);
    debug_assert_eq!(frame.len(), EDIT_HEADER_LEN + payload.len());
    Ok(frame)
}

fn level_byte(level: usize) -> u8 {
    u8::try_from(level).unwrap_or(u8::MAX)
}

fn put_tree_kind(w: &mut Writer, kind: LsmTreeKind) {
    match kind {
        LsmTreeKind::Rows => w.u8(TREE_ROWS),
        LsmTreeKind::Index(i) => {
            w.u8(TREE_INDEX);
            w.u32(i.get());
        }
    }
}

fn get_tree_kind(r: &mut Reader<'_>) -> std::result::Result<LsmTreeKind, EditDecodeError> {
    match r.u8()? {
        TREE_ROWS => Ok(LsmTreeKind::Rows),
        TREE_INDEX => Ok(LsmTreeKind::Index(IndexId::new(r.u32()?))),
        t => Err(EditDecodeError::invalid(ManifestError::UnknownTreeTag(t))),
    }
}

fn put_runs(w: &mut Writer, runs: &[super::RunRef]) {
    w.len(runs.len());
    for run in runs {
        put_run(w, run);
    }
}

fn get_runs(r: &mut Reader<'_>) -> std::result::Result<Vec<super::RunRef>, CodecError> {
    let n = r.count(MIN_RUN_REF_LEN)?;
    (0..n).map(|_| get_run(r)).collect()
}

fn put_op(w: &mut Writer, op: &EditOp) {
    match op {
        EditOp::Checkpoint {
            checkpoint_ts,
            system,
        } => {
            w.u8(OP_CHECKPOINT);
            w.u64(checkpoint_ts.get());
            put_file_ref(w, system);
        }
        EditOp::Table { table, edit } => {
            w.u8(OP_TABLE);
            w.u32(table.get());
            match edit {
                ComponentEdit::Replace(c) => {
                    w.u8(SUB_REPLACE);
                    put_component(w, c);
                }
                ComponentEdit::RaiseReplayFrom { ts, next_sequence } => {
                    w.u8(SUB_RAISE_REPLAY_FROM);
                    w.u64(ts.get());
                    w.u64(*next_sequence);
                }
                ComponentEdit::AddL0Runs {
                    runs,
                    indexes,
                    ts,
                    next_sequence,
                    live_bytes,
                } => {
                    w.u8(SUB_ADD_L0_RUNS);
                    w.len(runs.len());
                    for (kind, run) in runs {
                        put_tree_kind(w, *kind);
                        put_run(w, run);
                    }
                    w.u16(u16::try_from(indexes.len()).expect("index trees fit a u16"));
                    for (index, state) in indexes {
                        w.u32(index.get());
                        w.u8(state.tag());
                    }
                    w.u64(ts.get());
                    w.u64(*next_sequence);
                    w.u64(*live_bytes);
                }
                ComponentEdit::InstallBackfill { index, runs } => {
                    w.u8(SUB_INSTALL_BACKFILL);
                    w.u32(index.get());
                    put_runs(w, runs);
                }
                ComponentEdit::ApplyLevelEdit {
                    tree,
                    removed,
                    level,
                    added,
                } => {
                    w.u8(SUB_APPLY_LEVEL_EDIT);
                    put_tree_kind(w, *tree);
                    w.len(removed.len());
                    for (l, id) in removed {
                        w.u8(level_byte(*l));
                        w.u64(id.0);
                    }
                    w.u8(level_byte(*level));
                    put_runs(w, added);
                }
            }
        }
        EditOp::RemoveTable { table } => {
            w.u8(OP_REMOVE_TABLE);
            w.u32(table.get());
        }
        EditOp::Derived { key, state } => {
            w.u8(OP_DERIVED);
            match state {
                None => {
                    let (rep, id) = key.encode();
                    w.u8(DERIVED_REMOVED);
                    w.u8(rep);
                    w.u32(id);
                }
                Some(s) => {
                    w.u8(DERIVED_SET);
                    put_derived(w, *key, s);
                }
            }
        }
        EditOp::NextFileId { next } => {
            w.u8(OP_NEXT_FILE_ID);
            w.u64(next.0);
        }
        EditOp::IndexSegments { index, edit } => {
            w.u8(OP_INDEX_SEGMENTS);
            w.u32(index.get());
            match edit {
                IndexSegmentsEdit::Set(entry) => {
                    w.u8(SEG_SET);
                    put_index_segments(w, entry);
                }
                IndexSegmentsEdit::Flush {
                    table,
                    family,
                    segment,
                    replay_from,
                } => {
                    w.u8(SEG_FLUSH);
                    w.u32(table.get());
                    w.u8(family.tag());
                    put_segment_ref(w, segment);
                    w.u64(replay_from.get());
                }
                IndexSegmentsEdit::Merge { removed, added } => {
                    w.u8(SEG_MERGE);
                    w.len(removed.len());
                    for id in removed {
                        w.u64(id.0);
                    }
                    put_segment_ref(w, added);
                }
                IndexSegmentsEdit::RaiseReplayFrom { replay_from } => {
                    w.u8(SEG_RAISE_REPLAY_FROM);
                    w.u64(replay_from.get());
                }
                IndexSegmentsEdit::Remove => {
                    w.u8(SEG_REMOVE);
                }
            }
        }
        EditOp::AddBlobs { blobs } => {
            w.u8(OP_ADD_BLOBS);
            w.len(blobs.len());
            for b in blobs {
                put_blob_entry(w, b);
            }
        }
        EditOp::RemoveBlobs { ids } => {
            w.u8(OP_REMOVE_BLOBS);
            w.len(ids.len());
            for id in ids {
                w.u64(id.0);
            }
        }
    }
}

/// An entry framed as in a snapshot (`kind | kind_version | body_len | body`), with the
/// snapshot's unsupported rules; `kinds` are the kinds the op allows.
fn get_entry<'a>(
    r: &mut Reader<'a>,
    kinds: &[u8],
) -> std::result::Result<(u8, &'a [u8]), EditDecodeError> {
    let kind = r.u8()?;
    let kind_version = r.u8()?;
    let len = r.u32()? as usize;
    let body = r.bytes(len).map_err(|_| {
        EditDecodeError::invalid(ManifestError::Static("body_len exceeds the payload"))
    })?;
    if let Some(reason) = unsupported_entry_kind(kind, kind_version, body) {
        return Err(EditDecodeError::unsupported(reason));
    }
    if !kinds.contains(&kind) {
        return Err(EditDecodeError::invalid(ManifestError::WrongEntryKind {
            found: kind,
            expected_a: kinds[0],
            expected_b: kinds.get(1).copied(),
        }));
    }
    Ok((kind, body))
}

fn get_op(r: &mut Reader<'_>) -> std::result::Result<EditOp, EditDecodeError> {
    Ok(match r.u8()? {
        OP_CHECKPOINT => EditOp::Checkpoint {
            checkpoint_ts: Timestamp::new(r.u64()?),
            system: get_file_ref(r)?,
        },
        OP_TABLE => {
            let table = TableId::new(r.u32()?);
            let edit = match r.u8()? {
                SUB_REPLACE => {
                    let (kind, body) = get_entry(r, &[KIND_FULL_STATE, KIND_LSM])?;
                    ComponentEdit::Replace(get_component(kind, body)?)
                }
                SUB_RAISE_REPLAY_FROM => ComponentEdit::RaiseReplayFrom {
                    ts: Timestamp::new(r.u64()?),
                    next_sequence: r.u64()?,
                },
                SUB_ADD_L0_RUNS => {
                    let n = r.count(1 + MIN_RUN_REF_LEN)?;
                    let mut runs = Vec::with_capacity(n);
                    for _ in 0..n {
                        let kind = get_tree_kind(r)?;
                        runs.push((kind, get_run(r)?));
                    }
                    let n = r.u16()?;
                    let mut indexes = Vec::with_capacity(usize::from(n));
                    for _ in 0..n {
                        let index = IndexId::new(r.u32()?);
                        let tag = r.u8()?;
                        let state = IndexTreeState::from_tag(tag).ok_or(
                            EditDecodeError::invalid(ManifestError::InvalidIndexTreeState {
                                table: None,
                                index,
                                tag,
                            }),
                        )?;
                        indexes.push((index, state));
                    }
                    ComponentEdit::AddL0Runs {
                        runs,
                        indexes,
                        ts: Timestamp::new(r.u64()?),
                        next_sequence: r.u64()?,
                        live_bytes: r.u64()?,
                    }
                }
                SUB_INSTALL_BACKFILL => ComponentEdit::InstallBackfill {
                    index: IndexId::new(r.u32()?),
                    runs: get_runs(r)?,
                },
                SUB_APPLY_LEVEL_EDIT => {
                    let tree = get_tree_kind(r)?;
                    let n = r.count(9)?;
                    let mut removed = Vec::with_capacity(n);
                    for _ in 0..n {
                        let level = usize::from(r.u8()?);
                        removed.push((level, FileId(r.u64()?)));
                    }
                    ComponentEdit::ApplyLevelEdit {
                        tree,
                        removed,
                        level: usize::from(r.u8()?),
                        added: get_runs(r)?,
                    }
                }
                s => {
                    return Err(EditDecodeError::unsupported(
                        UnsupportedManifestReason::TableOp(s),
                    ));
                }
            };
            EditOp::Table { table, edit }
        }
        OP_REMOVE_TABLE => EditOp::RemoveTable {
            table: TableId::new(r.u32()?),
        },
        OP_DERIVED => match r.u8()? {
            DERIVED_REMOVED => {
                let rep = r.u8()?;
                let id = r.u32()?;
                if unsupported_entry_kind(KIND_DERIVED, super::ENTRY_KIND_VERSION, &[rep]).is_some()
                {
                    return Err(EditDecodeError::unsupported(
                        UnsupportedManifestReason::DerivedRep(rep),
                    ));
                }
                EditOp::Derived {
                    key: RepKey::decode(rep, id)?,
                    state: None,
                }
            }
            DERIVED_SET => {
                let (kind, body) = get_entry(r, &[KIND_DERIVED, KIND_PERSISTED])?;
                let (key, state) = get_derived(kind, body)?;
                EditOp::Derived {
                    key,
                    state: Some(state),
                }
            }
            s => {
                return Err(EditDecodeError::unsupported(
                    UnsupportedManifestReason::DerivedOp(s),
                ));
            }
        },
        OP_NEXT_FILE_ID => EditOp::NextFileId {
            next: FileId(r.u64()?),
        },
        OP_INDEX_SEGMENTS => {
            let index = IndexId::new(r.u32()?);
            let edit = match r.u8()? {
                SEG_SET => {
                    let (_, body) = get_entry(r, &[KIND_INDEX_SEGMENTS])?;
                    IndexSegmentsEdit::Set(get_index_segments(body)?)
                }
                SEG_FLUSH => {
                    let table = TableId::new(r.u32()?);
                    let family_tag = r.u8()?;
                    let family = IndexSegmentFamily::from_tag(family_tag).ok_or(
                        EditDecodeError::unsupported(
                            UnsupportedManifestReason::IndexSegmentsFlushFamily(family_tag),
                        ),
                    )?;
                    let segment = get_segment_ref(r)?;
                    let replay_from = Timestamp::new(r.u64()?);
                    IndexSegmentsEdit::Flush {
                        table,
                        family,
                        segment,
                        replay_from,
                    }
                }
                SEG_MERGE => {
                    let n = r.count(8)?;
                    let mut removed = Vec::with_capacity(n);
                    for _ in 0..n {
                        removed.push(FileId(r.u64()?));
                    }
                    let added = get_segment_ref(r)?;
                    IndexSegmentsEdit::Merge { removed, added }
                }
                SEG_RAISE_REPLAY_FROM => IndexSegmentsEdit::RaiseReplayFrom {
                    replay_from: Timestamp::new(r.u64()?),
                },
                SEG_REMOVE => IndexSegmentsEdit::Remove,
                s => {
                    return Err(EditDecodeError::unsupported(
                        UnsupportedManifestReason::IndexSegmentsOp(s),
                    ));
                }
            };
            EditOp::IndexSegments { index, edit }
        }
        OP_ADD_BLOBS => {
            let n = r.count(BLOB_ENTRY_LEN)?;
            let mut blobs = Vec::with_capacity(n);
            for _ in 0..n {
                blobs.push(get_blob_entry(r)?);
            }
            EditOp::AddBlobs { blobs }
        }
        OP_REMOVE_BLOBS => {
            let n = r.count(8)?;
            let mut ids = Vec::with_capacity(n);
            for _ in 0..n {
                ids.push(FileId(r.u64()?));
            }
            EditOp::RemoveBlobs { ids }
        }
        t => {
            return Err(EditDecodeError::unsupported(
                UnsupportedManifestReason::OpTag(t),
            ));
        }
    })
}

#[cfg(test)]
#[path = "edit_tests.rs"]
mod tests;
