//! Zero-allocation `Copy` error enums for manifest codecs, validation, and edits (`docs/internals/crates-and-errors.md`).

use std::fmt;

use rizzdb_core::{IndexId, TableId, Timestamp};

use super::LsmTreeKind;
use crate::codec::CodecError;
use crate::files::FileId;

/// Newer-binary feature rejected during manifest or edit decoding (`Copy`, `docs/internals/crates-and-errors.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnsupportedManifestReason {
    /// Unknown edit payload version byte.
    PayloadVersion(u8),
    /// Unknown edit op tag byte.
    OpTag(u8),
    /// Unknown table sub-op tag byte.
    TableOp(u8),
    /// Unknown derived sub-op tag byte.
    DerivedOp(u8),
    /// Unknown index segments sub-op tag byte.
    IndexSegmentsOp(u8),
    /// Unknown snapshot/edit entry kind byte.
    EntryKind(u8),
    /// Unknown `kind_version` for a known entry kind.
    EntryKindVersion {
        /// Entry kind byte.
        kind: u8,
        /// Observed `kind_version` byte.
        kind_version: u8,
    },
    /// Unknown derived `rep` byte.
    DerivedRep(u8),
    /// Unknown derived `state` byte.
    DerivedState(u8),
    /// Unknown index segments `family` byte.
    IndexSegmentsFamily(u8),
    /// Unknown index segments flush `family` byte.
    IndexSegmentsFlushFamily(u8),
}

impl fmt::Display for UnsupportedManifestReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::PayloadVersion(v) => write!(f, "unknown payload version {v}"),
            Self::OpTag(t) => write!(f, "unknown op tag {t}"),
            Self::TableOp(s) => write!(f, "unknown table op {s}"),
            Self::DerivedOp(s) => write!(f, "unknown derived op {s}"),
            Self::IndexSegmentsOp(s) => write!(f, "unknown index segments op {s}"),
            Self::EntryKind(k) => write!(f, "unknown kind {k}"),
            Self::EntryKindVersion { kind, kind_version } => {
                write!(f, "unknown kind_version {kind_version} of kind {kind}")
            }
            Self::DerivedRep(r) => write!(f, "derived entry: unknown rep {r}"),
            Self::DerivedState(s) => write!(f, "derived entry: unknown state {s}"),
            Self::IndexSegmentsFamily(tag) => {
                write!(f, "index segments entry: unknown family {tag}")
            }
            Self::IndexSegmentsFlushFamily(tag) => {
                write!(f, "index segments flush: unknown family {tag}")
            }
        }
    }
}

/// Zero-allocation `Copy` error for manifest encoding, decoding, validation, and edit application
/// (`docs/internals/crates-and-errors.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManifestError {
    /// Underlying binary codec error.
    Codec(CodecError),
    /// Torn snapshot framing (shorter than fixed header, entry framing past EOF, missing CRC).
    TornSnapshot {
        /// Optional entry index where framing ran past EOF.
        entry: Option<usize>,
        /// Static framing reason.
        reason: &'static str,
    },
    /// Manifest or edit payload exceeds `MAX_MANIFEST_LEN` (64 MiB).
    Oversized {
        /// Static label (`"length"` or `"edit payload"`).
        what: &'static str,
        /// Observed byte length.
        len: usize,
    },
    /// Snapshot manifest number differs from the filename's number.
    NumberMismatch {
        /// Decoded manifest number.
        found: u64,
        /// Expected manifest number parsed from filename (if valid).
        expected: Option<u64>,
    },
    /// Snapshot or edit body had unconsumed trailing bytes.
    BodyNotConsumed {
        /// Optional snapshot entry index.
        entry: Option<u32>,
        /// Underlying trailing-bytes codec error.
        err: CodecError,
        /// Whether trailing bytes were on an entry body or an edit payload.
        is_payload: bool,
    },
    /// Trailing bytes left after the last snapshot entry.
    TrailingAfterEntries(usize),
    /// Entry-level wire or ordering violation inside a snapshot (`entry {index}: ...`).
    EntryAt {
        /// Entry index inside the snapshot.
        index: u32,
        /// Static reason.
        reason: &'static str,
    },
    /// Entry-level wire or ordering violation carrying a numeric ID.
    EntryOrder {
        /// Entry index inside the snapshot.
        index: u32,
        /// Static reason.
        reason: &'static str,
        /// Offending numeric ID.
        id: u64,
    },
    /// Entry-level codec error at snapshot entry `index`.
    EntryCodec {
        /// Entry index inside the snapshot.
        index: u32,
        /// Underlying codec error.
        err: CodecError,
    },
    /// Newer-binary feature encountered in an entry or edit.
    Unsupported(UnsupportedManifestReason),
    /// Entry kind did not match the kinds allowed by its edit op.
    WrongEntryKind {
        /// Observed kind byte.
        found: u8,
        /// Expected first kind byte.
        expected_a: u8,
        /// Optional second allowed kind byte.
        expected_b: Option<u8>,
    },
    /// Unknown `LsmTreeKind` wire tag.
    UnknownTreeTag(u8),
    /// Retired `rep = 1` column projection derived entry (`ADR-0035`).
    RetiredProjectionRep,
    /// Invalid boolean byte on an index segment or entry.
    InvalidFlagByte {
        /// Static field name.
        what: &'static str,
        /// Observed byte.
        value: u8,
    },
    /// Invalid `IndexTreeState` tag.
    InvalidIndexTreeState {
        /// Optional owning table ID.
        table: Option<TableId>,
        /// Index ID.
        index: IndexId,
        /// Observed tag byte.
        tag: u8,
    },
    /// LSM `level_count` outside `1..=7`.
    InvalidLevelCount {
        /// Optional owning table ID.
        table: Option<TableId>,
        /// Optional tree kind.
        tree: Option<LsmTreeKind>,
        /// Observed level count.
        count: usize,
    },
    /// LSM index trees not strictly ascending by `IndexId`.
    UnsortedIndexTrees(TableId),
    /// Blob entries not strictly ascending by `FileId`.
    UnsortedBlobEntries(FileId),
    /// `system.replay_from != checkpoint_ts`.
    SystemReplayFromMismatch {
        /// System entry `replay_from`.
        system: Timestamp,
        /// Manifest `checkpoint_ts`.
        checkpoint_ts: Timestamp,
    },
    /// Map key disagrees with entry's embedded ID.
    KeyMismatch {
        /// Entry kind label (`"table entry"`, `"index segments entry"`, `"blob entry"`).
        what: &'static str,
        /// ID stored inside the entry.
        entry_id: u64,
        /// Map key ID.
        key_id: u64,
    },
    /// Derived entry `replay_from` exceeds `checkpoint_ts`.
    DerivedReplayAboveCheckpoint {
        /// Derived index ID.
        index: IndexId,
        /// Entry `replay_from`.
        replay_from: Timestamp,
        /// Manifest `checkpoint_ts`.
        checkpoint_ts: Timestamp,
    },
    /// File ID `>= next_file_id`.
    FileIdOutOfLease {
        /// Offending file ID.
        id: FileId,
        /// Manifest `next_file_id`.
        next_file_id: FileId,
    },
    /// File ID referenced more than once across the manifest.
    DuplicateFileId(FileId),
    /// LSM tree rule violation on a specific table/tree/level/run.
    LsmTreeRule {
        /// Owning table ID.
        table: TableId,
        /// Tree kind (`Rows` or `Index`).
        tree: LsmTreeKind,
        /// Optional level index.
        level: Option<u8>,
        /// Optional offending run file ID.
        run_id: Option<FileId>,
        /// Static rule message.
        reason: &'static str,
    },
    /// LSM level-0 timestamp overlap between adjacent runs.
    LsmL0Overlap {
        /// Owning table ID.
        table: TableId,
        /// Tree kind.
        tree: LsmTreeKind,
        /// Newer run file ID.
        newer_id: FileId,
        /// Newer run `min_ts`.
        newer_min_ts: Timestamp,
        /// Older run file ID.
        older_id: FileId,
        /// Older run `max_ts`.
        older_max_ts: Timestamp,
    },
    /// LSM run named twice in the same table entry.
    LsmDuplicateRun {
        /// Owning table ID.
        table: TableId,
        /// Duplicated run file ID.
        run_id: FileId,
    },
    /// Index segments invariant violation.
    IndexSegmentsRule {
        /// Index ID.
        index: IndexId,
        /// Optional segment file ID.
        file_id: Option<FileId>,
        /// Static rule message.
        reason: &'static str,
    },
    /// Component edit violation on `table`.
    ComponentEditRule {
        /// Target table ID.
        table: TableId,
        /// Optional secondary table/index/run ID.
        subject: Option<u64>,
        /// Static rule message.
        reason: &'static str,
    },
    /// Full-state table component has no file reference.
    FullStateWithoutFile(TableId),
    /// `AddL0Runs` timestamp bound violation on `table`.
    AddL0RunsTsRule {
        /// Target table ID.
        table: TableId,
        /// Optional offending run file ID.
        run_id: Option<FileId>,
        /// Observed timestamp.
        found: Timestamp,
        /// Violated timestamp bound.
        bound: Timestamp,
        /// Violation kind (`0` = `ts < replay_from`, `1` = `run.max_ts > ts`, `2` = `run.min_ts <= old`).
        kind: u8,
    },
    /// Level edit missing target tree on `table`.
    LevelEditMissingTree {
        /// Target table ID.
        table: TableId,
        /// Missing tree kind.
        tree: LsmTreeKind,
    },
    /// Stale or invalid level edit on an LSM tree.
    LevelEditRule {
        /// Owning table ID.
        table: TableId,
        /// Tree kind.
        tree: LsmTreeKind,
        /// Level index.
        level: u16,
        /// Optional missing run file ID.
        run_id: Option<FileId>,
        /// Static rule message.
        reason: &'static str,
    },
    /// `EditOp::Checkpoint` lowered `checkpoint_ts`.
    CheckpointTsRegression {
        /// Proposed `checkpoint_ts`.
        found: Timestamp,
        /// Current `checkpoint_ts`.
        current: Timestamp,
    },
    /// `EditOp::NextFileId` lowered `next_file_id`.
    NextFileIdRegression {
        /// Proposed `next_file_id`.
        found: FileId,
        /// Current `next_file_id`.
        current: FileId,
    },
    /// `EditOp` failed at op index `op` while applying a `ManifestEdit`.
    OpFailed {
        /// Zero-based op index inside `ManifestEdit::ops`.
        op: u32,
        /// Static or compact op failure summary.
        kind: ManifestOpFailure,
    },
    /// Static manifest invariant violation.
    Static(&'static str),
}

/// Compact `Copy` payload for `ManifestError::OpFailed` (non-recursive so `ManifestError: Copy`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManifestOpFailure {
    /// `Checkpoint` lowered `checkpoint_ts`.
    CheckpointTsRegression {
        /// Proposed `checkpoint_ts`.
        found: Timestamp,
        /// Current `checkpoint_ts`.
        current: Timestamp,
    },
    /// `NextFileId` lowered `next_file_id`.
    NextFileIdRegression {
        /// Proposed `next_file_id`.
        found: FileId,
        /// Current `next_file_id`.
        current: FileId,
    },
    /// `RemoveTable` for a missing table.
    RemoveMissingTable(TableId),
    /// `Derived` removal for a missing entry.
    RemoveMissingDerived(IndexId),
    /// `AddBlobs` duplicate file ID.
    DuplicateBlobFileId(FileId),
    /// `RemoveBlobs` unknown file ID.
    UnknownBlobFileId(FileId),
    /// `ComponentEdit` rule violation.
    ComponentEdit {
        /// Target table ID.
        table: TableId,
        /// Optional subject ID.
        subject: Option<u64>,
        /// Static rule message.
        reason: &'static str,
    },
    /// Full-state entry without a file.
    FullStateWithoutFile(TableId),
    /// `AddL0Runs` timestamp bound violation.
    AddL0RunsTsRule {
        /// Target table ID.
        table: TableId,
        /// Optional run file ID.
        run_id: Option<FileId>,
        /// Observed timestamp.
        found: Timestamp,
        /// Violated bound.
        bound: Timestamp,
        /// Violation kind.
        kind: u8,
    },
    /// Level edit missing target tree.
    LevelEditMissingTree {
        /// Target table ID.
        table: TableId,
        /// Missing tree kind.
        tree: LsmTreeKind,
    },
    /// LSM tree rule violation triggered after applying a component edit.
    LsmTree {
        /// Owning table ID.
        table: TableId,
        /// Tree kind.
        tree: LsmTreeKind,
        /// Optional level index.
        level: Option<u8>,
        /// Optional run file ID.
        run_id: Option<FileId>,
        /// Static rule message.
        reason: &'static str,
    },
    /// LSM L0 overlap triggered after applying a component edit.
    LsmL0Overlap {
        /// Owning table ID.
        table: TableId,
        /// Tree kind.
        tree: LsmTreeKind,
        /// Newer run file ID.
        newer_id: FileId,
        /// Newer run `min_ts`.
        newer_min_ts: Timestamp,
        /// Older run file ID.
        older_id: FileId,
        /// Older run `max_ts`.
        older_max_ts: Timestamp,
    },
    /// LSM duplicate run triggered after applying a component edit.
    LsmDuplicateRun {
        /// Owning table ID.
        table: TableId,
        /// Duplicated run file ID.
        run_id: FileId,
    },
    /// Level edit failure on an LSM tree.
    LevelEdit {
        /// Owning table ID.
        table: TableId,
        /// Tree kind.
        tree: LsmTreeKind,
        /// Level index.
        level: u16,
        /// Optional missing run file ID.
        run_id: Option<FileId>,
        /// Static rule message.
        reason: &'static str,
    },
    /// Index segments edit failure.
    IndexSegments {
        /// Index ID.
        index: IndexId,
        /// Optional segment file ID.
        file_id: Option<FileId>,
        /// Static rule message.
        reason: &'static str,
    },
    /// Static op failure.
    Static(&'static str),
}

impl ManifestError {
    /// Attaches snapshot entry index `index` to entry-scoped codec/trailing-byte errors.
    pub(super) fn at_entry(self, index: u32) -> Self {
        match self {
            Self::BodyNotConsumed {
                err, is_payload, ..
            } => Self::BodyNotConsumed {
                entry: Some(index),
                err,
                is_payload,
            },
            Self::Codec(err) => Self::EntryCodec { index, err },
            Self::RetiredProjectionRep => Self::EntryAt {
                index,
                reason: "derived entry: rep 1 (removed column projection, ADR-0035)",
            },
            other => other,
        }
    }

    /// Wraps an op-level error with its zero-based op index `op`.
    pub(super) fn at_op(self, op: usize) -> Self {
        let kind = match self {
            Self::CheckpointTsRegression { found, current } => {
                ManifestOpFailure::CheckpointTsRegression { found, current }
            }
            Self::NextFileIdRegression { found, current } => {
                ManifestOpFailure::NextFileIdRegression { found, current }
            }
            Self::ComponentEditRule {
                table,
                subject,
                reason,
            } => ManifestOpFailure::ComponentEdit {
                table,
                subject,
                reason,
            },
            Self::FullStateWithoutFile(table) => ManifestOpFailure::FullStateWithoutFile(table),
            Self::AddL0RunsTsRule {
                table,
                run_id,
                found,
                bound,
                kind,
            } => ManifestOpFailure::AddL0RunsTsRule {
                table,
                run_id,
                found,
                bound,
                kind,
            },
            Self::LevelEditMissingTree { table, tree } => {
                ManifestOpFailure::LevelEditMissingTree { table, tree }
            }
            Self::LsmTreeRule {
                table,
                tree,
                level,
                run_id,
                reason,
            } => ManifestOpFailure::LsmTree {
                table,
                tree,
                level,
                run_id,
                reason,
            },
            Self::LsmL0Overlap {
                table,
                tree,
                newer_id,
                newer_min_ts,
                older_id,
                older_max_ts,
            } => ManifestOpFailure::LsmL0Overlap {
                table,
                tree,
                newer_id,
                newer_min_ts,
                older_id,
                older_max_ts,
            },
            Self::LsmDuplicateRun { table, run_id } => {
                ManifestOpFailure::LsmDuplicateRun { table, run_id }
            }
            Self::LevelEditRule {
                table,
                tree,
                level,
                run_id,
                reason,
            } => ManifestOpFailure::LevelEdit {
                table,
                tree,
                level,
                run_id,
                reason,
            },
            Self::IndexSegmentsRule {
                index,
                file_id,
                reason,
            } => ManifestOpFailure::IndexSegments {
                index,
                file_id,
                reason,
            },
            Self::OpFailed { kind, .. } => kind,
            Self::Static(s) => ManifestOpFailure::Static(s),
            Self::InvalidLevelCount {
                table: Some(table),
                tree: Some(tree),
                ..
            } => ManifestOpFailure::LsmTree {
                table,
                tree,
                level: None,
                run_id: None,
                reason: "level_count outside 1..=7",
            },
            _ => ManifestOpFailure::Static("manifest op failed"),
        };
        Self::OpFailed {
            op: u32::try_from(op).unwrap_or(u32::MAX),
            kind,
        }
    }
}

impl From<CodecError> for ManifestError {
    #[inline]
    fn from(err: CodecError) -> Self {
        Self::Codec(err)
    }
}

fn fmt_component_edit(
    f: &mut fmt::Formatter<'_>,
    table: TableId,
    subject: Option<u64>,
    reason: &'static str,
) -> fmt::Result {
    match (reason, subject) {
        ("Replace names another table", Some(s)) => {
            write!(f, "Replace of table {table} names table {s}")
        }
        ("Replace of LSM table", None) => {
            write!(f, "Replace of LSM table {table}")
        }
        ("Replace with an LSM entry over an existing entry", None) => {
            write!(
                f,
                "Replace of table {table} with an LSM entry over an existing entry"
            )
        }
        ("RaiseReplayFrom without an entry", None) => {
            write!(f, "RaiseReplayFrom of table {table} without an entry")
        }
        ("AddL0Runs to full-state table", None) => {
            write!(f, "AddL0Runs to full-state table {table}")
        }
        ("AddL0Runs missing target tree", Some(s)) => {
            write!(f, "AddL0Runs of table {table}: no Index(IndexId({s})) tree")
        }
        ("AddL0Runs missing target tree", None) => {
            write!(f, "AddL0Runs of table {table}: no Rows tree")
        }
        ("backfill install missing index tree", Some(s)) => {
            write!(f, "backfill install of table {table}: no index {s} tree")
        }
        ("replay_from at u64::MAX cannot advance", None) => {
            write!(f, "table {table} replay_from at u64::MAX cannot advance")
        }
        (_, Some(s)) => write!(f, "table {table}: {reason} ({s})"),
        (_, None) => write!(f, "table {table}: {reason}"),
    }
}

fn fmt_add_l0_ts(
    f: &mut fmt::Formatter<'_>,
    table: TableId,
    run_id: Option<FileId>,
    found: Timestamp,
    bound: Timestamp,
    kind: u8,
) -> fmt::Result {
    match kind {
        0 => write!(
            f,
            "AddL0Runs of table {table} at {found} below its replay_from {bound}"
        ),
        1 => write!(
            f,
            "AddL0Runs of table {table}: run {} max_ts {found} above {bound}",
            run_id.map_or(0, |id| id.0)
        ),
        _ => write!(
            f,
            "AddL0Runs of table {table}: run {} min_ts {found} not above replay_from {bound}",
            run_id.map_or(0, |id| id.0)
        ),
    }
}

fn fmt_level_edit(
    f: &mut fmt::Formatter<'_>,
    table: TableId,
    tree: LsmTreeKind,
    level: u16,
    run_id: Option<FileId>,
    reason: &'static str,
) -> fmt::Result {
    match run_id {
        Some(id) if reason == "stale edit: run is not in level" => write!(
            f,
            "table {table} {tree:?} tree: stale edit: run {} is not in level {level}",
            id.0
        ),
        Some(id) => write!(
            f,
            "table {table} {tree:?} tree: {reason}: run {} level {level}",
            id.0
        ),
        None if reason == "output level beyond max" => write!(
            f,
            "table {table} {tree:?} tree: output level {level} beyond {}",
            super::MAX_LSM_LEVELS - 1
        ),
        None => write!(f, "table {table} {tree:?} tree: {reason} (level {level})"),
    }
}

impl fmt::Display for ManifestOpFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::CheckpointTsRegression { found, current } => {
                write!(f, "checkpoint_ts {found} below the current {current}")
            }
            Self::NextFileIdRegression { found, current } => {
                write!(
                    f,
                    "next_file_id {} below the current {}",
                    found.0, current.0
                )
            }
            Self::RemoveMissingTable(table) => {
                write!(f, "RemoveTable of table {table} without an entry")
            }
            Self::RemoveMissingDerived(id) => {
                write!(f, "removal of derived entry Index({id:?}) without one")
            }
            Self::DuplicateBlobFileId(id) => write!(f, "AddBlobs duplicate file id {}", id.0),
            Self::UnknownBlobFileId(id) => write!(f, "RemoveBlobs of unknown file id {}", id.0),
            Self::ComponentEdit {
                table,
                subject,
                reason,
            } => fmt_component_edit(f, table, subject, reason),
            Self::FullStateWithoutFile(table) => {
                write!(f, "full-state entry of table {table} without a file")
            }
            Self::AddL0RunsTsRule {
                table,
                run_id,
                found,
                bound,
                kind,
            } => fmt_add_l0_ts(f, table, run_id, found, bound, kind),
            Self::LevelEditMissingTree { table, tree } => {
                write!(f, "level edit of table {table}: no {tree:?} tree")
            }
            Self::LsmTree {
                table,
                tree,
                level: Some(l),
                run_id: Some(id),
                reason,
            } => write!(
                f,
                "LSM table {table} {tree} tree: level {l}: run {} {reason}",
                id.0
            ),
            Self::LsmTree {
                table,
                tree,
                level: Some(l),
                run_id: None,
                reason,
            } => write!(f, "LSM table {table} {tree} tree: level {l}: {reason}"),
            Self::LsmTree {
                table,
                tree,
                level: None,
                run_id: _,
                reason,
            } => write!(f, "LSM table {table} {tree} tree: {reason}"),
            Self::LsmL0Overlap {
                table,
                tree,
                newer_id,
                newer_min_ts,
                older_id,
                older_max_ts,
            } => write!(
                f,
                "LSM table {table} {tree} tree: level 0 run {} (min_ts {newer_min_ts}) not above run {} (max_ts {older_max_ts})",
                newer_id.0, older_id.0
            ),
            Self::LsmDuplicateRun { table, run_id } => {
                write!(f, "LSM table {table}: run {} named twice", run_id.0)
            }
            Self::LevelEdit {
                table,
                tree,
                level,
                run_id,
                reason,
            } => fmt_level_edit(f, table, tree, level, run_id, reason),
            Self::IndexSegments {
                index,
                file_id: Some(id),
                reason,
            } => write!(f, "index segments {index}: segment {} {reason}", id.0),
            Self::IndexSegments {
                index,
                file_id: None,
                reason,
            } => write!(f, "index segments {index}: {reason}"),
            Self::Static(msg) => f.write_str(msg),
        }
    }
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Codec(err) => fmt::Display::fmt(&err, f),
            Self::TornSnapshot {
                entry: Some(i),
                reason,
            } => write!(f, "torn: entry {i}: {reason}"),
            Self::TornSnapshot {
                entry: None,
                reason,
            } => f.write_str(reason),
            Self::Oversized { what, len } => write!(f, "{what} {len} above 64 MiB"),
            Self::NumberMismatch {
                found,
                expected: Some(exp),
            } => write!(
                f,
                "number {found} differs from the name \"MANIFEST-{exp:020}\""
            ),
            Self::NumberMismatch {
                found,
                expected: None,
            } => write!(f, "number {found} differs from the name"),
            Self::BodyNotConsumed {
                entry: Some(i),
                err,
                is_payload,
            } => {
                let what = if is_payload { "payload" } else { "body" };
                write!(f, "entry {i}: {what} not consumed exactly ({err})")
            }
            Self::BodyNotConsumed {
                entry: None,
                err,
                is_payload,
            } => {
                let what = if is_payload { "payload" } else { "body" };
                write!(f, "{what} not consumed exactly ({err})")
            }
            Self::TrailingAfterEntries(n) => {
                write!(
                    f,
                    "{n} bytes after the last entry (entries not consumed exactly)"
                )
            }
            Self::EntryAt { index, reason } => write!(f, "entry {index}: {reason}"),
            Self::EntryOrder { index, reason, id } => {
                write!(f, "entry {index}: {reason} ({id})")
            }
            Self::EntryCodec { index, err } => write!(f, "entry {index}: {err}"),
            Self::Unsupported(r) => fmt::Display::fmt(&r, f),
            Self::WrongEntryKind {
                found,
                expected_a,
                expected_b: Some(b),
            } => write!(f, "entry of kind {found}, expected [{expected_a}, {b}]"),
            Self::WrongEntryKind {
                found,
                expected_a,
                expected_b: None,
            } => write!(f, "entry of kind {found}, expected [{expected_a}]"),
            Self::UnknownTreeTag(t) => write!(f, "unknown tree tag {t}"),
            Self::RetiredProjectionRep => {
                f.write_str("derived entry: rep 1 (removed column projection, ADR-0035)")
            }
            Self::InvalidFlagByte { what, value } => write!(f, "{what} {value}"),
            Self::InvalidIndexTreeState {
                table: Some(t),
                index,
                tag,
            } => write!(f, "LSM table {t} index {index}: state {tag}"),
            Self::InvalidIndexTreeState {
                table: None,
                index,
                tag,
            } => write!(f, "index {index}: state {tag}"),
            Self::InvalidLevelCount {
                table: Some(t),
                tree: Some(tr),
                count,
            } => write!(
                f,
                "LSM table {t} {tr} tree: level_count {count} outside 1..=7"
            ),
            Self::InvalidLevelCount { count, .. } => {
                write!(f, "level_count {count} outside 1..=7")
            }
            Self::UnsortedIndexTrees(t) => {
                write!(f, "LSM table {t}: index trees not ascending by id")
            }
            Self::UnsortedBlobEntries(id) => {
                write!(
                    f,
                    "blob entries not strictly ascending by file id ({})",
                    id.0
                )
            }
            Self::SystemReplayFromMismatch {
                system,
                checkpoint_ts,
            } => write!(
                f,
                "system replay_from {system} differs from checkpoint_ts {checkpoint_ts}"
            ),
            Self::KeyMismatch {
                what,
                entry_id,
                key_id,
            } => write!(f, "{what} {entry_id} keyed as {key_id}"),
            Self::DerivedReplayAboveCheckpoint {
                index,
                replay_from,
                checkpoint_ts,
            } => write!(
                f,
                "derived entry Index({index:?}): replay_from {replay_from} above checkpoint_ts {checkpoint_ts}"
            ),
            Self::FileIdOutOfLease { id, next_file_id } => write!(
                f,
                "file id {} not below next_file_id {}",
                id.0, next_file_id.0
            ),
            Self::DuplicateFileId(id) => write!(f, "file id {} referenced twice", id.0),
            Self::LsmTreeRule {
                table,
                tree,
                level: Some(l),
                run_id: Some(id),
                reason,
            } => write!(
                f,
                "LSM table {table} {tree} tree: level {l}: run {} {reason}",
                id.0
            ),
            Self::LsmTreeRule {
                table,
                tree,
                level: Some(l),
                run_id: None,
                reason,
            } => write!(f, "LSM table {table} {tree} tree: level {l}: {reason}"),
            Self::LsmTreeRule {
                table,
                tree,
                level: None,
                run_id: _,
                reason,
            } => write!(f, "LSM table {table} {tree} tree: {reason}"),
            Self::LsmL0Overlap {
                table,
                tree,
                newer_id,
                newer_min_ts,
                older_id,
                older_max_ts,
            } => write!(
                f,
                "LSM table {table} {tree} tree: level 0 run {} (min_ts {newer_min_ts}) not above run {} (max_ts {older_max_ts})",
                newer_id.0, older_id.0
            ),
            Self::LsmDuplicateRun { table, run_id } => {
                write!(f, "LSM table {table}: run {} named twice", run_id.0)
            }
            Self::IndexSegmentsRule {
                index,
                file_id: Some(id),
                reason,
            } => write!(f, "index segments {index}: segment {} {reason}", id.0),
            Self::IndexSegmentsRule {
                index,
                file_id: None,
                reason,
            } => write!(f, "index segments {index}: {reason}"),
            Self::ComponentEditRule {
                table,
                subject,
                reason,
            } => fmt_component_edit(f, table, subject, reason),
            Self::FullStateWithoutFile(table) => {
                write!(f, "full-state entry of table {table} without a file")
            }
            Self::AddL0RunsTsRule {
                table,
                run_id,
                found,
                bound,
                kind,
            } => fmt_add_l0_ts(f, table, run_id, found, bound, kind),
            Self::LevelEditMissingTree { table, tree } => {
                write!(f, "level edit of table {table}: no {tree:?} tree")
            }
            Self::LevelEditRule {
                table,
                tree,
                level,
                run_id,
                reason,
            } => fmt_level_edit(f, table, tree, level, run_id, reason),
            Self::CheckpointTsRegression { found, current } => {
                write!(f, "checkpoint_ts {found} below the current {current}")
            }
            Self::NextFileIdRegression { found, current } => {
                write!(
                    f,
                    "next_file_id {} below the current {}",
                    found.0, current.0
                )
            }
            Self::OpFailed { op, kind } => write!(f, "op {op}: {kind}"),
            Self::Static(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ManifestError {}

/// Classification of an [`EditDecodeError`] (`Copy`, zero-allocation, `docs/internals/crates-and-errors.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditDecodeErrorKind {
    /// A newer binary's: an unknown payload version, op tag or `Table` sub-tag, an unknown
    /// `Derived` sub-tag, or an entry with an unknown kind, `kind_version`, `rep` or state.
    Unsupported(UnsupportedManifestReason),
    /// Malformed: truncated, not consumed exactly, an entry of the wrong kind for its op, an
    /// unknown tree tag or index state, or a broken entry body.
    Invalid(ManifestError),
}

/// Why a [`super::ManifestEdit`] payload does not decode (`Copy`, zero-allocation, `docs/internals/crates-and-errors.md`).
///
/// Hoisting `op_plus_one` out of [`EditDecodeErrorKind`] lets Rust reuse [`ManifestError`]'s enum
/// tag niche and keeps `size_of::<EditDecodeError>() <= 64` (`ADR-0126`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EditDecodeError {
    /// Optional one-based op index (`op + 1`) inside the edit payload.
    pub op_plus_one: Option<core::num::NonZeroU32>,
    /// Typed decode failure kind.
    pub kind: EditDecodeErrorKind,
}

impl EditDecodeError {
    /// Constructs an [`EditDecodeErrorKind::Unsupported`] without an op index.
    #[inline]
    pub const fn unsupported(reason: UnsupportedManifestReason) -> Self {
        Self {
            op_plus_one: None,
            kind: EditDecodeErrorKind::Unsupported(reason),
        }
    }

    /// Constructs an [`EditDecodeErrorKind::Invalid`] without an op index.
    #[inline]
    pub const fn invalid(reason: ManifestError) -> Self {
        Self {
            op_plus_one: None,
            kind: EditDecodeErrorKind::Invalid(reason),
        }
    }

    /// Attaches the zero-based op index `op`.
    #[inline]
    pub const fn with_op(mut self, op: usize) -> Self {
        let one_based = if op >= (u32::MAX as usize) {
            u32::MAX
        } else {
            (op as u32) + 1
        };
        self.op_plus_one = core::num::NonZeroU32::new(one_based);
        self
    }
}

impl From<CodecError> for EditDecodeError {
    #[inline]
    fn from(err: CodecError) -> Self {
        Self::invalid(ManifestError::Codec(err))
    }
}

impl From<ManifestError> for EditDecodeError {
    #[inline]
    fn from(reason: ManifestError) -> Self {
        Self::invalid(reason)
    }
}

impl fmt::Display for EditDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(i) = self.op_plus_one {
            write!(f, "op {}: ", i.get() - 1)?;
        }
        match &self.kind {
            EditDecodeErrorKind::Unsupported(reason) => fmt::Display::fmt(reason, f),
            EditDecodeErrorKind::Invalid(reason) => fmt::Display::fmt(reason, f),
        }
    }
}

impl std::error::Error for EditDecodeError {}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(core::mem::size_of::<ManifestError>() <= 56);
    assert!(core::mem::size_of::<EditDecodeError>() <= 64);
};

/// Typed error returned by [`super::ManifestV2::decode_checked`] (`docs/internals/crates-and-errors.md`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManifestDecodeError {
    /// Torn snapshot (no complete CRC-valid snapshot frame).
    Invalid(String),
    /// Structural corruption in snapshot, edit log, or final manifest state.
    Corrupted(String),
    /// Manifest written in another format or by a newer binary.
    Unsupported(rizzdb_core::Error),
}

impl fmt::Display for ManifestDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(reason) | Self::Corrupted(reason) => f.write_str(reason),
            Self::Unsupported(err) => fmt::Display::fmt(err, f),
        }
    }
}

impl std::error::Error for ManifestDecodeError {}
