//! Manifest files: format 8 (format generation C; ADR 0036, Phase 26 spec, "Manifest v8"), a
//! snapshot frame in format 2's layout (Phase 13a spec, "Manifest format 2"; ADR 0012, ADR 0018
//! as amended) with a per-file salt, followed by edit frames ([`ManifestEdit`]). Formats 3
//! (Phase 22) to 7 (Phase 25b) had format 2's layout under a new magic and no salt or edits.
//! Format 1 (P0, one checkpoint), format 2 (before Phase 22), format 3 (before Phase 23), format
//! 4 (before Phase 24b), format 5 (before Phase 25a), format 6 (before Phase 25b) and format 7
//! (before Phase 26) are recognized and refused, never read (Phases 19, 22, 23, 24b, 25a, 25b
//! and 26, decision D2); the format 1 encoder is kept for the test fixtures. "Format 2" below
//! names the layout of the snapshot's body, which format 8 keeps.
//!
//! A manifest is `MANIFEST-<n:020>`, and recovery uses the highest-numbered file whose snapshot
//! frame is complete and CRC-valid (ADR 0012, ADR 0036 decision 4); a torn snapshot falls back
//! to the previous file. Everything after a CRC-valid snapshot is reported, never skipped
//! (cleanup may already have deleted what an older manifest references): a snapshot that
//! breaks a structural rule of [`ManifestV2::decode_checked`], a CRC-valid edit frame that does
//! not decode or apply, a CRC-valid frame after a torn one (a hole) and a final manifest that
//! breaks a rule are `CheckpointCorrupted` ([`ManifestDecode::Corrupted`]). The first short or
//! CRC-invalid edit frame ends the log (a torn tail). A CRC-valid manifest of an older format or
//! of a newer binary is unsupported, so recovery never falls back past it either.

use std::collections::BTreeMap;

use nexdb_core::{Error, IndexId, Result, TableId, Timestamp};

use crate::codec::{Reader, Writer};
use crate::files::{FileId, FileKind, FileRef};
use crate::vfs::Vfs;

/// Format 1 manifest magic (last byte = format version).
pub const MANIFEST_MAGIC: [u8; 8] = *b"NXMAN\0\0\x01";
/// Format 2 manifest magic (before Phase 22): recognized and refused.
pub const MANIFEST_V2_MAGIC: [u8; 8] = *b"NXMAN\0\0\x02";
/// Format 3 manifest magic (Phase 22): recognized and refused (a database written before
/// Phase 23).
pub const MANIFEST_V3_MAGIC: [u8; 8] = *b"NXMAN\0\0\x03";
/// Format 4 manifest magic (Phase 23): recognized and refused (a database written before Phase
/// 24b).
pub const MANIFEST_V4_MAGIC: [u8; 8] = *b"NXMAN\0\0\x04";
/// Format 5 manifest magic (Phase 24b): recognized and refused (a database written before Phase
/// 25a: its column runs are Phase 15's format 1).
pub const MANIFEST_V5_MAGIC: [u8; 8] = *b"NXMAN\0\0\x05";
/// Format 6 manifest magic (Phase 25a, format generation A): recognized and refused (a database
/// written before Phase 25b: payload format 5, which may hold column projections).
pub const MANIFEST_V6_MAGIC: [u8; 8] = *b"NXMAN\0\0\x06";
/// Format 7 manifest magic (Phase 25b, format generation B): recognized and refused (a database
/// written before Phase 26: a whole manifest per file, no salt, no edits).
pub const MANIFEST_V7_MAGIC: [u8; 8] = *b"NXMAN\0\0\x07";
/// Format 8 manifest magic (Phase 26a, format generation C; ADR 0036): the format this binary
/// writes and reads, a snapshot frame (format 2's layout plus a salt) and edit frames. Run
/// files, index file version 2, WAL segment format 6 and payload format 6 are unchanged.
pub const MANIFEST_V8_MAGIC: [u8; 8] = *b"NXMAN\0\0\x08";
/// The payload version of every edit frame this binary writes and reads: it names the encoding
/// **and** the apply rules of every [`EditOp`] (ADR 0036 decision 1). Changing either is a new
/// version, and this one is then refused like any old format (decision D2).
pub const EDIT_PAYLOAD_VERSION: u8 = 1;
/// An edit frame's header: `salt: u64 | seq: u64 | len: u32 | crc32c: u32`.
pub const EDIT_HEADER_LEN: usize = 8 + 8 + 4 + 4;
/// The `kind_version` of every format 2 entry kind written by this binary.
pub const ENTRY_KIND_VERSION: u8 = 1;
/// Largest manifest file (snapshot and edits; ADR 0036 decision 3: a writer rolls before an
/// edit frame would take the file above it), and largest snapshot frame (refused at encode).
pub const MAX_MANIFEST_LEN: usize = 64 << 20;
/// Largest `level_count` of an LSM tree.
pub const MAX_LSM_LEVELS: usize = 7;

const KIND_SYSTEM: u8 = 1;
const KIND_FULL_STATE: u8 = 2;
const KIND_LSM: u8 = 3;
const KIND_DERIVED: u8 = 4;
/// Kind 5, persisted derived (Phase 14 spec, "Manifest entry kind 5"): a 13b binary refuses it
/// as unknown (`Unsupported`).
const KIND_PERSISTED: u8 = 5;
/// The highest entry kind this binary knows.
const KIND_LAST: u8 = KIND_PERSISTED;
/// The only `state` of a kind 4 entry (`rebuild-required`).
const DERIVED_STATE_REBUILD_REQUIRED: u8 = 1;
/// The `rep` of a column projection's derived entry before Phase 25b: invalid in a format 8
/// manifest (a broken rule, not a newer binary's key; ADR 0035 decision 5).
const REP_RETIRED_PROJECTION: u8 = 1;
/// Fixed part of a snapshot frame: magic, salt, `n`, `checkpoint_ts`, `next_file_id`,
/// `entry_count`.
const FIXED_LEN: usize = 8 + 8 + 8 + 8 + 8 + 4;
/// Where the salt sits in a snapshot frame (after the magic).
const SALT_AT: usize = 8;
const FILE_REF_LEN: usize = 8 + 8 + 4;
/// Smallest encoded `RunRef`: a `FileRef`, four `u64`s and two empty keys.
const MIN_RUN_REF_LEN: usize = FILE_REF_LEN + 4 * 8 + 2 * 4;

/// File name of manifest `n`.
pub fn manifest_name(n: u64) -> String {
    format!("MANIFEST-{n:020}")
}

/// The number in a manifest file name.
pub fn parse_manifest_name(name: &str) -> Option<u64> {
    parse_number(name.strip_prefix("MANIFEST-")?)
}

/// File name of the P0 checkpoint at `ts`.
pub fn checkpoint_name(ts: Timestamp) -> String {
    format!("checkpoint-{:020}.ckpt", ts.get())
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
// Format 1
// ---------------------------------------------------------------------------------------------

/// A format 1 manifest (P0 and Phases 9–12): one checkpoint file. Only encoded, by the test
/// fixtures of the refusal tests (`crate::testing::write_manifest_v1`); never decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    /// Manifest number.
    pub n: u64,
    /// Checkpoint file name.
    pub checkpoint: String,
    /// Checkpoint timestamp.
    pub checkpoint_ts: Timestamp,
    /// Checkpoint file length.
    pub checkpoint_len: u64,
    /// CRC32C of the checkpoint file.
    pub checkpoint_crc: u32,
}

impl Manifest {
    /// The format 1 encoding (written only by P0 binaries and test fixtures from Phase 13a on).
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.raw(&MANIFEST_MAGIC);
        w.u64(self.n);
        w.str(&self.checkpoint);
        w.u64(self.checkpoint_ts.get());
        w.u64(self.checkpoint_len);
        w.u32(self.checkpoint_crc);
        seal(w)
    }
}

/// Appends the CRC of everything written.
fn seal(w: Writer) -> Vec<u8> {
    let mut bytes = w.into_bytes();
    let crc = crc32c::crc32c(&bytes);
    bytes.extend_from_slice(&crc.to_le_bytes());
    bytes
}

/// The bytes before a valid trailing CRC.
fn check_crc(data: &[u8]) -> Option<&[u8]> {
    let (body, crc) = data.split_at_checked(data.len().checked_sub(4)?)?;
    (crc32c::crc32c(body).to_le_bytes() == crc).then_some(body)
}

// ---------------------------------------------------------------------------------------------
// Format 2
// ---------------------------------------------------------------------------------------------

/// The system component's entry: the catalog history and `next_txn_id` as of `replay_from`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SystemEntry {
    /// Equals the manifest's `checkpoint_ts`.
    pub replay_from: Timestamp,
    /// The `.sys` file; a decoded or encoded entry always has one. An `Option` since the
    /// removed format 1 upgrade synthesized entries without files (Phase 19 keeps the type).
    pub file: Option<FileRef>,
}

/// A full-state table component (the reference and columnar test authorities): one `.tbl`
/// file holding the table's live rows at `written_at ≤ replay_from`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FullStateEntry {
    /// The table.
    pub table: TableId,
    /// WAL records with `commit_ts > replay_from` are replayed into the component.
    pub replay_from: Timestamp,
    /// The table's next row sequence at `replay_from`.
    pub next_sequence: u64,
    /// A decoded or encoded entry always has one. An `Option` since the removed format 1
    /// upgrade synthesized entries without files (review 13a-2.1; Phase 19 keeps the type).
    pub file: Option<FileRef>,
}

/// One run of an LSM tree as the manifest records it (Phase 13b, "Run file"): its file and a
/// copy of the run's properties, so a manifest can be checked and compactions planned without
/// opening files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunRef {
    /// The `.run` file.
    pub file: FileRef,
    /// Entries in the run.
    pub entries: u64,
    /// Sum of the encoded values.
    pub data_bytes: u64,
    /// Smallest entry timestamp.
    pub min_ts: Timestamp,
    /// Largest entry timestamp (`≤` the entry's `replay_from`).
    pub max_ts: Timestamp,
    /// Smallest key.
    pub min_key: Box<[u8]>,
    /// Largest key (`≥ min_key`).
    pub max_key: Box<[u8]>,
}

/// The levels of one LSM tree. Level 0 lists runs newest first (non-increasing `max_ts`);
/// levels ≥ 1 hold non-overlapping runs sorted by key. Between 1 and [`MAX_LSM_LEVELS`]
/// levels; the default is one empty level 0.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LsmTree {
    /// Levels, level 0 first.
    pub levels: Vec<Vec<RunRef>>,
}

impl Default for LsmTree {
    fn default() -> Self {
        Self {
            levels: vec![Vec::new()],
        }
    }
}

impl LsmTree {
    /// Every run, level by level.
    pub fn runs(&self) -> impl Iterator<Item = &RunRef> + '_ {
        self.levels.iter().flatten()
    }
}

/// An LSM table component (Phase 13b, "The table's manifest entry").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LsmEntry {
    /// The table.
    pub table: TableId,
    /// The `freeze_ts` of the newest flushed memtable, or a checkpoint's `C`.
    pub replay_from: Timestamp,
    /// The table's next row sequence at `replay_from`.
    pub next_sequence: u64,
    /// The authority's live bytes at `replay_from`.
    pub live_bytes: u64,
    /// The row tree.
    pub rows: LsmTree,
    /// The key tree.
    pub keys: LsmTree,
    /// Phase 23 (ADR 0029 decision 1): the trees of the table's ordered indexes, by id. The
    /// entry lists exactly the ordered indexes of the table that are not dropped; one created
    /// above `replay_from` may be missing (replay adds it).
    pub indexes: Vec<IndexTreeEntry>,
}

/// Phase 23: the tree of one ordered index in an LSM entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexTreeEntry {
    /// The index.
    pub index: IndexId,
    /// Its build state (ADR 0030).
    pub state: IndexTreeState,
    /// Its levels.
    pub tree: LsmTree,
}

/// Phase 23 (ADR 0030): the build state of an index tree in the manifest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IndexTreeState {
    /// The backfill is not installed (tag 1).
    Building,
    /// The backfill is installed as the tree's last level (tag 2).
    Backfilled,
}

impl IndexTreeState {
    /// The persisted tag.
    pub const fn tag(self) -> u8 {
        match self {
            IndexTreeState::Building => 1,
            IndexTreeState::Backfilled => 2,
        }
    }

    /// The state of a persisted tag.
    pub const fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            1 => Some(IndexTreeState::Building),
            2 => Some(IndexTreeState::Backfilled),
            _ => None,
        }
    }
}

impl LsmEntry {
    /// The table's trees in list order: the row tree, the key tree, then the index trees by
    /// id (Phase 23).
    pub fn trees(&self) -> impl Iterator<Item = (LsmTreeKind, &LsmTree)> {
        [
            (LsmTreeKind::Rows, &self.rows),
            (LsmTreeKind::Keys, &self.keys),
        ]
        .into_iter()
        .chain(
            self.indexes
                .iter()
                .map(|i| (LsmTreeKind::Index(i.index), &i.tree)),
        )
    }

    /// The tree `kind`, if the entry has it.
    pub fn tree(&self, kind: LsmTreeKind) -> Option<&LsmTree> {
        match kind {
            LsmTreeKind::Rows => Some(&self.rows),
            LsmTreeKind::Keys => Some(&self.keys),
            LsmTreeKind::Index(id) => self.indexes.iter().find(|i| i.index == id).map(|i| &i.tree),
        }
    }

    /// The state of index `id`'s tree, if the entry has it.
    pub fn index_state(&self, id: IndexId) -> Option<IndexTreeState> {
        self.indexes.iter().find(|i| i.index == id).map(|i| i.state)
    }

    /// Sets the entry's index trees to `indexes` (by id): a listed tree the entry lacks is
    /// added empty, an unlisted one is removed (Phase 23 item 8: a dropped index; its runs
    /// leave the manifest), and a listed `Backfilled` state is set (states only advance).
    pub fn merge_indexes(&mut self, indexes: &[(IndexId, IndexTreeState)]) {
        self.indexes
            .retain(|i| indexes.iter().any(|(id, _)| *id == i.index));
        for (id, state) in indexes {
            match self.indexes.iter_mut().find(|i| i.index == *id) {
                // States only advance (an edit made before an install may list `Building`).
                Some(i) => {
                    if *state == IndexTreeState::Backfilled {
                        i.state = *state;
                    }
                }
                None => self.indexes.push(IndexTreeEntry {
                    index: *id,
                    state: *state,
                    tree: LsmTree::default(),
                }),
            }
        }
        self.indexes.sort_by_key(|i| i.index);
    }

    /// The index trees and their states, by id.
    pub fn index_states(&self) -> Vec<(IndexId, IndexTreeState)> {
        self.indexes.iter().map(|i| (i.index, i.state)).collect()
    }

    /// An entry without runs: every tree empty.
    pub fn empty(
        table: TableId,
        replay_from: Timestamp,
        next_sequence: u64,
        live_bytes: u64,
    ) -> Self {
        let tree = || LsmTree {
            levels: vec![Vec::new()],
        };
        Self {
            table,
            replay_from,
            next_sequence,
            live_bytes,
            rows: tree(),
            keys: tree(),
            indexes: Vec::new(),
        }
    }

    /// The tree `kind` for an edit, if the entry has it.
    pub fn tree_mut(&mut self, kind: LsmTreeKind) -> Option<&mut LsmTree> {
        match kind {
            LsmTreeKind::Rows => Some(&mut self.rows),
            LsmTreeKind::Keys => Some(&mut self.keys),
            LsmTreeKind::Index(id) => self
                .indexes
                .iter_mut()
                .find(|i| i.index == id)
                .map(|i| &mut i.tree),
        }
    }

    /// Every run of every tree.
    pub fn runs(&self) -> impl Iterator<Item = &RunRef> {
        self.trees().flat_map(|(_, t)| t.runs())
    }
}

/// A table's component.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableComponent {
    /// Kind 2: one full-state file.
    FullState(FullStateEntry),
    /// Kind 3: LSM runs (Phase 13b).
    Lsm(LsmEntry),
}

impl TableComponent {
    /// The table.
    pub fn table(&self) -> TableId {
        match self {
            TableComponent::FullState(e) => e.table,
            TableComponent::Lsm(e) => e.table,
        }
    }

    /// The component's replay point.
    pub fn replay_from(&self) -> Timestamp {
        match self {
            TableComponent::FullState(e) => e.replay_from,
            TableComponent::Lsm(e) => e.replay_from,
        }
    }

    /// The table's next row sequence at `replay_from`.
    pub fn next_sequence(&self) -> u64 {
        match self {
            TableComponent::FullState(e) => e.next_sequence,
            TableComponent::Lsm(e) => e.next_sequence,
        }
    }

    /// Every file the component references, with its kind (`Table` or `Run`).
    pub fn files(&self) -> Box<dyn Iterator<Item = (FileKind, FileRef)> + '_> {
        match self {
            TableComponent::FullState(e) => {
                Box::new(e.file.into_iter().map(|f| (FileKind::Table, f)))
            }
            TableComponent::Lsm(e) => Box::new(e.runs().map(|r| (FileKind::Run, r.file))),
        }
    }
}

/// A derived representation (Phase 13: rebuilt after recovery, Phase 14: persisted or
/// rebuilt): a bitmap index. Phase 25b (ADR 0035 decision 5): `rep = 1`, a column projection,
/// is invalid; an enum, so that a later kind adds a variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RepKey {
    /// `rep = 2`.
    Index(IndexId),
}

impl RepKey {
    fn encode(self) -> (u8, u32) {
        match self {
            RepKey::Index(id) => (2, id.get()),
        }
    }

    fn decode(rep: u8, id: u32) -> std::result::Result<Self, String> {
        match rep {
            REP_RETIRED_PROJECTION => {
                Err("derived entry: rep 1 (a column projection, before Phase 25b)".to_owned())
            }
            2 => Ok(RepKey::Index(IndexId::new(id))),
            _ => Err(format!("derived entry: unknown rep {rep}")),
        }
    }

    /// The kind of the representation's persisted file: an index file (Phase 14).
    pub const fn file_kind(self) -> FileKind {
        match self {
            RepKey::Index(_) => FileKind::Index,
        }
    }
}

/// A persisted derived component (kind 5, Phase 14): its file is a valid state of the
/// representation at `replay_from` (Phase 14 invariant P1), and the WAL after `replay_from`
/// is retained for it (P2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DerivedEntry {
    /// WAL records with `commit_ts > replay_from` are replayed into the representation; at
    /// most the manifest's `checkpoint_ts`.
    pub replay_from: Timestamp,
    /// The `.idx` (index) file.
    pub file: FileRef,
}

/// The durable state of a derived representation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DerivedState {
    /// Kind 4: no persisted state; rebuilt through the Phase 11 handover after recovery
    /// (`state = 1`). Such entries never hold the WAL (Phase 14 invariant P2).
    RebuildRequired,
    /// Kind 5 (Phase 14): a persisted file and its replay point; holds the WAL (P2).
    Persisted(DerivedEntry),
}

impl DerivedState {
    /// The persisted entry, if any.
    pub const fn persisted(&self) -> Option<&DerivedEntry> {
        match self {
            DerivedState::RebuildRequired => None,
            DerivedState::Persisted(e) => Some(e),
        }
    }

    /// The persisted entry's `replay_from`; `None` for `rebuild-required`.
    pub fn replay_from(&self) -> Option<Timestamp> {
        self.persisted().map(|e| e.replay_from)
    }
}

/// A format 2 manifest: the database's components with their files and replay points.
///
/// Invariants (checked by [`ManifestV2::encode`] and [`ManifestV2::decode_checked`]): the
/// system entry's `replay_from` is `checkpoint_ts`; every encoded system and full-state entry
/// names a file; every file id (derived files included) is in `1..next_file_id` and
/// referenced once; LSM trees satisfy the level rules; a persisted derived entry's
/// `replay_from` is at most `checkpoint_ts` (Phase 14 invariant P3).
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
    /// Derived representations.
    pub derived: BTreeMap<RepKey, DerivedState>,
}

/// A decoded manifest. Only format 8 decodes: its snapshot (format 2's layout) with its edits
/// applied (Phases 19, 22, 23, 24b, 25a, 25b and 26: formats 1 to 7 are unsupported).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnyManifest {
    /// Format 8: the snapshot with every edit of the log applied.
    V2(ManifestV2),
}

/// The [`ManifestDecode::Unsupported`] reason of a CRC-valid format 1 manifest (a P0
/// database, Phase 19 decision D2).
pub const MANIFEST_V1_UNSUPPORTED: &str =
    "manifest v1 (a P0 database), which this binary no longer reads (Phase 19, decision D2)";

/// The [`ManifestDecode::Unsupported`] reason of a CRC-valid format 2 manifest (a database
/// written before Phase 22, decision D2).
pub const MANIFEST_V2_UNSUPPORTED: &str = "manifest v2, a database written before Phase 22, which \
     this binary no longer reads (decision D2)";

/// The [`ManifestDecode::Unsupported`] reason of a CRC-valid format 3 manifest (a database
/// written before Phase 23, decision D2).
pub const MANIFEST_V3_UNSUPPORTED: &str = "manifest v3, a database written before Phase 23, which \
     this binary no longer reads (decision D2)";

/// The [`ManifestDecode::Unsupported`] reason of a CRC-valid format 4 manifest (a database
/// written before Phase 24b, decision D2).
pub const MANIFEST_V4_UNSUPPORTED: &str = "manifest v4, a database written before Phase 24b, \
     which this binary no longer reads (decision D2)";

/// The [`ManifestDecode::Unsupported`] reason of a CRC-valid format 5 manifest (a database
/// written before Phase 25a, decision D2; Phase 25 decision 13).
pub const MANIFEST_V5_UNSUPPORTED: &str = "manifest v5, a database written before Phase 25a, \
     which this binary no longer reads (decision D2)";

/// The [`ManifestDecode::Unsupported`] reason of a CRC-valid format 6 manifest (a database
/// written before Phase 25b, decision D2; Phase 25 decision 13: its catalog or derived entries
/// may hold column projections, which are retired, ADR 0035).
pub const MANIFEST_V6_UNSUPPORTED: &str = "manifest v6, a database written before Phase 25b, \
     which this binary no longer reads (decision D2)";

/// The [`ManifestDecode::Unsupported`] reason of a CRC-valid format 7 manifest (a database
/// written before Phase 26, decision D2; Phase 26 decision 8: format generation C changes only
/// the manifest, ADR 0036 decision 7).
pub const MANIFEST_V7_UNSUPPORTED: &str = "manifest v7, a database written before Phase 26, \
     which this binary no longer reads (decision D2)";

/// The reasons of the older formats 1 to 7, by format byte.
const OLD_MANIFEST_REASONS: [&str; 7] = [
    MANIFEST_V1_UNSUPPORTED,
    MANIFEST_V2_UNSUPPORTED,
    MANIFEST_V3_UNSUPPORTED,
    MANIFEST_V4_UNSUPPORTED,
    MANIFEST_V5_UNSUPPORTED,
    MANIFEST_V6_UNSUPPORTED,
    MANIFEST_V7_UNSUPPORTED,
];

/// Whether an [`ManifestDecode::Unsupported`] reason is one of an older binary's manifest
/// ([`MANIFEST_V1_UNSUPPORTED`] to [`MANIFEST_V7_UNSUPPORTED`]), not a newer one's.
pub fn is_old_manifest_reason(reason: &str) -> bool {
    OLD_MANIFEST_REASONS.contains(&reason)
}

/// What decoding a manifest file found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManifestDecode {
    /// A valid manifest: the snapshot with the edits of its log applied (a torn last edit
    /// dropped).
    Valid(AnyManifest),
    /// Torn: no complete, CRC-valid snapshot frame (shorter than its framing, a CRC mismatch,
    /// or no manifest magic). Recovery falls back to an older manifest (ADR 0036 decision 4).
    Invalid(String),
    /// A CRC-valid snapshot that breaks a structural rule, a CRC-valid edit frame that does not
    /// decode or apply (or carries the wrong `seq`), a CRC-valid frame after a torn one (a
    /// hole), a final manifest that breaks a rule, or a file above [`MAX_MANIFEST_LEN`]: a
    /// writer's bug, reported as `CheckpointCorrupted` and **never** a fallback, since cleanup
    /// may already have deleted the files an older manifest references (ADR 0036 decision 4,
    /// Phase 26 finding M9).
    Corrupted(String),
    /// CRC-valid, but written by a newer binary (an unknown format byte, an entry with an
    /// unknown kind or `kind_version`, an edit with an unknown payload version or op), a
    /// format 1 manifest ([`MANIFEST_V1_UNSUPPORTED`]) or a format 2 to 7 manifest
    /// ([`MANIFEST_V2_UNSUPPORTED`] to [`MANIFEST_V7_UNSUPPORTED`]). Recovery must not fall back
    /// past it (an older manifest may name files the newer one already retired), so it fails.
    /// A format byte above 8 is refused on the magic alone: its layout is unknown, so no CRC
    /// can be checked.
    Unsupported(String),
}

impl AnyManifest {
    /// Decodes a manifest file by its magic; `None` unless valid.
    pub fn decode(name: &str, data: &[u8]) -> Option<Self> {
        match Self::decode_outcome(name, data) {
            ManifestDecode::Valid(m) => Some(m),
            ManifestDecode::Invalid(_)
            | ManifestDecode::Corrupted(_)
            | ManifestDecode::Unsupported(_) => None,
        }
    }

    /// Decodes a manifest file, telling torn files from corrupted and unsupported ones (Phase
    /// 26 spec, "Recovery of a manifest", steps 1–5).
    pub fn decode_outcome(name: &str, data: &[u8]) -> ManifestDecode {
        if data.len() > MAX_MANIFEST_LEN {
            return ManifestDecode::Corrupted(format!("length {} above 64 MiB", data.len()));
        }
        if data.len() < 8 || data[..7] != MANIFEST_MAGIC[..7] {
            return ManifestDecode::Invalid("torn: no manifest magic".to_owned());
        }
        match data[7] {
            8 => decode_v8(name, data),
            // Formats 0 to 7 ended in a CRC over the whole file.
            v @ 0..=7 => {
                if check_crc(data).is_none() {
                    ManifestDecode::Invalid("torn or CRC mismatch".to_owned())
                } else if v == 0 {
                    ManifestDecode::Unsupported("manifest format 0".to_owned())
                } else {
                    ManifestDecode::Unsupported(OLD_MANIFEST_REASONS[usize::from(v) - 1].to_owned())
                }
            }
            v => ManifestDecode::Unsupported(format!("manifest format {v}")),
        }
    }

    /// The manifest number.
    pub fn n(&self) -> u64 {
        match self {
            AnyManifest::V2(m) => m.n,
        }
    }

    /// The checkpoint timestamp (format 2: the system component's `replay_from`).
    pub fn checkpoint_ts(&self) -> Timestamp {
        match self {
            AnyManifest::V2(m) => m.checkpoint_ts,
        }
    }
}

/// The length of the snapshot frame at the start of a format 8 file, CRC included, from its
/// framing (`entry_count` and each entry's `body_len`); the reason if the framing runs past the
/// file (a torn snapshot).
fn snapshot_frame_len(data: &[u8]) -> std::result::Result<usize, String> {
    let mut r = Reader::new(data);
    r.bytes(FIXED_LEN - 4)
        .map_err(|_| "torn: shorter than the fixed part".to_owned())?;
    // Each entry is at least its 6-byte framing.
    let count = r
        .count(6)
        .map_err(|_| "torn: entry_count exceeds the file".to_owned())?;
    for i in 0..count {
        let framed = r.bytes(2).and_then(|_| r.u32());
        let len = framed.map_err(|_| format!("torn: entry {i}: framing past the file"))?;
        r.bytes(len as usize)
            .map_err(|_| format!("torn: entry {i}: body_len exceeds the file"))?;
    }
    r.bytes(4)
        .map_err(|_| "torn: no room for the snapshot's CRC".to_owned())?;
    Ok(data.len() - r.remaining())
}

/// Recovery's read of one format 8 file (Phase 26 spec, "Recovery of a manifest"; ADR 0036
/// decision 4): the snapshot, then the edit frames in order up to the first short or
/// CRC-invalid one, the hole check over the rest, and the final rules.
fn decode_v8(name: &str, data: &[u8]) -> ManifestDecode {
    let end = match snapshot_frame_len(data) {
        Ok(end) => end,
        Err(reason) => return ManifestDecode::Invalid(reason),
    };
    let Some(body) = check_crc(&data[..end]) else {
        return ManifestDecode::Invalid("torn or CRC mismatch".to_owned());
    };
    if let Some(reason) = unsupported_entry(body) {
        return ManifestDecode::Unsupported(reason);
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
            Err(EditDecodeError::Unsupported(reason)) => {
                return ManifestDecode::Unsupported(format!("edit {frame_seq}: {reason}"));
            }
            Err(EditDecodeError::Invalid(reason)) => {
                return ManifestDecode::Corrupted(format!("edit {frame_seq}: {reason}"));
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
    ManifestDecode::Valid(AnyManifest::V2(m))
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
    let mut digest = crc32c::crc32c(&header[..20]);
    digest = crc32c::crc32c_append(digest, payload);
    (digest == crc).then_some((u64_at(8), payload))
}

/// The entry framing (kind, `kind_version`, `body_len`) of a CRC-valid format 8 snapshot body:
/// the first entry with an unknown kind or `kind_version`, or a derived entry (kind 4 or 5) with
/// an unknown `rep` or a kind 4 entry with an unknown `state`, if any: a newer binary may add a
/// representation or a derived state without a new kind, so these are unsupported too (review
/// of Phase 14 item 3, L2). Framing errors are left to the full decode (corrupted).
fn unsupported_entry(body: &[u8]) -> Option<String> {
    let mut r = Reader::new(body.get(FIXED_LEN - 4..)?);
    let count = r.u32().ok()?;
    for i in 0..count {
        let kind = r.u8().ok()?;
        let kind_version = r.u8().ok()?;
        let len = r.u32().ok()? as usize;
        let entry = r.bytes(len).ok()?;
        if let Some(reason) = unsupported_entry_kind(kind, kind_version, entry) {
            return Some(format!("entry {i}: {reason}"));
        }
    }
    None
}

/// Whether one entry (kind, `kind_version`, body) is a newer binary's (see
/// [`unsupported_entry`]); edits reuse it for the entries they carry.
fn unsupported_entry_kind(kind: u8, kind_version: u8, entry: &[u8]) -> Option<String> {
    if !(KIND_SYSTEM..=KIND_LAST).contains(&kind) {
        return Some(format!("unknown kind {kind}"));
    }
    if kind_version != ENTRY_KIND_VERSION {
        return Some(format!(
            "unknown kind_version {kind_version} of kind {kind}"
        ));
    }
    if kind == KIND_DERIVED || kind == KIND_PERSISTED {
        // Body: `rep: u8 | id: u32 | ...`; kind 4 then `state: u8`.
        if let Some(&rep) = entry.first()
            && rep != REP_RETIRED_PROJECTION
            && RepKey::decode(rep, 0).is_err()
        {
            return Some(format!("derived entry: unknown rep {rep}"));
        }
        if kind == KIND_DERIVED
            && let Some(&state) = entry.get(5)
            && state != DERIVED_STATE_REBUILD_REQUIRED
        {
            return Some(format!("derived entry: unknown state {state}"));
        }
    }
    None
}

/// The valid manifest with the highest number, if any. Torn ones (no complete, CRC-valid
/// snapshot frame) are skipped (ADR 0012's rule, ADR 0036 decision 4).
///
/// # Errors
///
/// `CheckpointCorrupted` naming the file if the highest file with a CRC-valid snapshot is
/// [`ManifestDecode::Corrupted`] (a broken snapshot, an invalid edit, a hole, a broken final
/// manifest, a file above [`MAX_MANIFEST_LEN`]): never a fallback. `Unsupported` if a
/// CRC-valid manifest numbered above every valid one was written by a newer binary or is of an
/// older format ([`ManifestDecode::Unsupported`], naming it); I/O errors.
pub fn newest_valid_manifest(vfs: &dyn Vfs, names: &[String]) -> Result<Option<AnyManifest>> {
    let mut manifests: Vec<_> = names
        .iter()
        .filter_map(|n| parse_manifest_name(n).map(|k| (k, n)))
        .collect();
    manifests.sort();
    for (_, name) in manifests.into_iter().rev() {
        let file = vfs.open(name)?;
        let len = file.len()?;
        let outcome = if len > MAX_MANIFEST_LEN as u64 {
            // Not read: a writer never makes a file this long.
            ManifestDecode::Corrupted(format!("length {len} above 64 MiB"))
        } else {
            AnyManifest::decode_outcome(name, &file.read_all()?)
        };
        match outcome {
            ManifestDecode::Valid(m) => return Ok(Some(m)),
            ManifestDecode::Invalid(_) => {}
            ManifestDecode::Corrupted(reason) => return Err(crate::files::corrupted(name, reason)),
            ManifestDecode::Unsupported(reason) if is_old_manifest_reason(&reason) => {
                return Err(Error::Unsupported {
                    message: format!("{name}: {reason}"),
                });
            }
            ManifestDecode::Unsupported(reason) => {
                return Err(Error::Unsupported {
                    message: format!("{name} was written by a newer binary: {reason}"),
                });
            }
        }
    }
    Ok(None)
}

fn put_file_ref(w: &mut Writer, f: &FileRef) {
    w.u64(f.id.0);
    w.u64(f.len);
    w.u32(f.footer_crc);
}

fn get_file_ref(r: &mut Reader<'_>) -> std::result::Result<FileRef, String> {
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

fn get_key(r: &mut Reader<'_>) -> std::result::Result<Box<[u8]>, String> {
    let n = r.count(1)?;
    Ok(r.bytes(n)?.into())
}

fn put_run(w: &mut Writer, run: &RunRef) {
    put_file_ref(w, &run.file);
    w.u64(run.entries);
    w.u64(run.data_bytes);
    w.u64(run.min_ts.get());
    w.u64(run.max_ts.get());
    put_key(w, &run.min_key);
    put_key(w, &run.max_key);
}

fn get_run(r: &mut Reader<'_>) -> std::result::Result<RunRef, String> {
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

fn get_tree(r: &mut Reader<'_>) -> std::result::Result<LsmTree, String> {
    let level_count = usize::from(r.u8()?);
    if !(1..=MAX_LSM_LEVELS).contains(&level_count) {
        return Err(format!("level_count {level_count} outside 1..=7"));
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
fn put_entry(w: &mut Writer, kind: u8, kind_version: u8, body: &[u8]) {
    w.u8(kind);
    w.u8(kind_version);
    w.len(body.len());
    w.raw(body);
}

/// A table component as one entry (kind 2 or 3; snapshots and `Replace` edits).
fn put_component(w: &mut Writer, c: &TableComponent) {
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
            put_tree(&mut body, &e.keys);
            // Phase 23 (manifest v4): the index trees.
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
fn get_component(kind: u8, bytes: &[u8]) -> std::result::Result<TableComponent, String> {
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
        let rows = get_tree(&mut b).map_err(|e| format!("LSM table {table} rows tree: {e}"))?;
        let keys = get_tree(&mut b).map_err(|e| format!("LSM table {table} keys tree: {e}"))?;
        let count = b.u16()?;
        let mut indexes: Vec<IndexTreeEntry> = Vec::new();
        for _ in 0..count {
            let index = IndexId::new(b.u32()?);
            let tag = b.u8()?;
            let state = IndexTreeState::from_tag(tag)
                .ok_or_else(|| format!("LSM table {table} index {index}: state {tag}"))?;
            let tree = get_tree(&mut b)
                .map_err(|e| format!("LSM table {table} index {index} tree: {e}"))?;
            if indexes.last().is_some_and(|l| l.index >= index) {
                return Err(format!(
                    "LSM table {table}: index trees not ascending by id"
                ));
            }
            indexes.push(IndexTreeEntry { index, state, tree });
        }
        TableComponent::Lsm(LsmEntry {
            table,
            replay_from,
            next_sequence,
            live_bytes,
            rows,
            keys,
            indexes,
        })
    };
    b.finish()
        .map_err(|e| format!("body not consumed exactly ({e})"))?;
    Ok(c)
}

/// A derived state as one entry (kind 4 or 5; snapshots and `Derived` edits).
fn put_derived(w: &mut Writer, key: RepKey, state: &DerivedState) {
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
fn get_derived(kind: u8, bytes: &[u8]) -> std::result::Result<(RepKey, DerivedState), String> {
    let mut b = Reader::new(bytes);
    let rep = b.u8()?;
    let id = b.u32()?;
    let state = if kind == KIND_DERIVED {
        match b.u8()? {
            DERIVED_STATE_REBUILD_REQUIRED => DerivedState::RebuildRequired,
            s => return Err(format!("derived entry: unknown state {s}")),
        }
    } else {
        DerivedState::Persisted(DerivedEntry {
            replay_from: Timestamp::new(b.u64()?),
            file: get_file_ref(&mut b)?,
        })
    };
    b.finish()
        .map_err(|e| format!("body not consumed exactly ({e})"))?;
    Ok((RepKey::decode(rep, id)?, state))
}

/// Checks the rules of one LSM tree of an entry at `replay_from`.
fn check_tree(tree: &LsmTree, replay_from: Timestamp) -> std::result::Result<(), String> {
    if !(1..=MAX_LSM_LEVELS).contains(&tree.levels.len()) {
        return Err(format!("level_count {} outside 1..=7", tree.levels.len()));
    }
    for (l, level) in tree.levels.iter().enumerate() {
        for run in level {
            if run.min_key > run.max_key {
                return Err(format!(
                    "level {l}: run {} min_key above max_key",
                    run.file.id.0
                ));
            }
            if run.min_ts > run.max_ts {
                return Err(format!(
                    "level {l}: run {} min_ts above max_ts",
                    run.file.id.0
                ));
            }
            if run.max_ts > replay_from {
                return Err(format!(
                    "level {l}: run {} max_ts above replay_from",
                    run.file.id.0
                ));
            }
        }
        for pair in level.windows(2) {
            if l == 0 {
                if pair[1].max_ts > pair[0].max_ts {
                    return Err("level 0: max_ts increases (not newest first)".to_owned());
                }
            } else if pair[0].max_key >= pair[1].min_key {
                return Err(format!(
                    "level {l}: runs not sorted by key or overlapping (max_key ≥ next min_key)"
                ));
            }
        }
    }
    Ok(())
}

/// Checks the rules local to one table component.
fn check_component(c: &TableComponent) -> std::result::Result<(), String> {
    match c {
        TableComponent::FullState(e) => {
            if e.file.is_none() {
                return Err(format!(
                    "full-state entry of table {} without a file",
                    e.table
                ));
            }
            Ok(())
        }
        TableComponent::Lsm(e) => {
            for (kind, tree) in e.trees() {
                check_tree(tree, e.replay_from)
                    .map_err(|r| format!("LSM table {} {kind} tree: {r}", e.table))?;
            }
            Ok(())
        }
    }
}

impl ManifestV2 {
    /// The format 8 encoding of a manifest file holding only its snapshot frame, under `salt`
    /// (`Vfs::random_u64`, new per file; ADR 0036 decision 1).
    ///
    /// # Errors
    ///
    /// The violated rule if the manifest breaks one (an entry without a file — the in-memory
    /// manifest of an upgrade, review 13a-2.1 —, a file id outside `1..next_file_id` or
    /// referenced twice, a broken LSM tree), or if the encoding exceeds [`MAX_MANIFEST_LEN`].
    pub fn encode(&self, salt: u64) -> std::result::Result<Vec<u8>, String> {
        self.validate()?;
        let bytes = self.serialize(salt);
        if bytes.len() > MAX_MANIFEST_LEN {
            return Err(format!("length {} above 64 MiB", bytes.len()));
        }
        Ok(bytes)
    }

    /// The snapshot frame without any rule check: magic, salt, format 2's body, CRC32C over
    /// all of it.
    fn serialize(&self, salt: u64) -> Vec<u8> {
        let mut w = Writer::new();
        w.raw(&MANIFEST_V8_MAGIC);
        w.u64(salt);
        w.u64(self.n);
        w.u64(self.checkpoint_ts.get());
        w.u64(self.next_file_id.0);
        w.len(1 + self.tables.len() + self.derived.len());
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
        seal(w)
    }

    /// Decodes a format 8 manifest file (its snapshot and its edits); `None` unless valid.
    pub fn decode(name: &str, data: &[u8]) -> Option<Self> {
        Self::decode_checked(name, data).ok()
    }

    /// [`ManifestV2::decode`], naming the reason: a torn file, a broken rule, an invalid edit
    /// or an unsupported format ([`AnyManifest::decode_outcome`]). The snapshot's rules (Phase
    /// 13a spec, "Manifest decode rules"): length ≤ 64 MiB; magic and CRC; `n` equals the name;
    /// known kind and `kind_version`; entries consumed exactly; exactly one system entry,
    /// first, with `replay_from == checkpoint_ts`; table entries (kinds 2 and 3) before derived
    /// entries, tables strictly ascending by id, derived entries (kinds 4 and 5 together)
    /// strictly ascending by `(rep, id)`, so each key once; every system and full-state entry
    /// names a file; every file id (derived files included) in `1..next_file_id` and
    /// referenced once; LSM trees: `level_count` in `1..=7`, level 0 `max_ts` non-increasing,
    /// levels ≥ 1 sorted by `min_key` with `max_key[i] < min_key[i+1]`, every run `min_key ≤
    /// max_key` and `min_ts ≤ max_ts ≤ replay_from`; a kind 5 entry's `replay_from ≤
    /// checkpoint_ts` (Phase 14 spec, "Manifest entry kind 5"). The manifest after the last
    /// edit satisfies the same in-memory rules ([`ManifestV2::check`]).
    pub fn decode_checked(name: &str, data: &[u8]) -> std::result::Result<Self, String> {
        match AnyManifest::decode_outcome(name, data) {
            ManifestDecode::Valid(AnyManifest::V2(m)) => Ok(m),
            ManifestDecode::Invalid(reason)
            | ManifestDecode::Corrupted(reason)
            | ManifestDecode::Unsupported(reason) => Err(reason),
        }
    }

    /// Decodes a CRC-valid snapshot frame without its CRC (from the magic on), with its rules.
    fn decode_body(name: &str, body: &[u8]) -> std::result::Result<Self, String> {
        let mut r = Reader::new(body);
        if r.bytes(8)? != MANIFEST_V8_MAGIC {
            return Err("magic".to_owned());
        }
        let _salt = r.u64()?;
        let n = r.u64()?;
        if parse_manifest_name(name) != Some(n) {
            return Err(format!("number {n} differs from the name {name:?}"));
        }
        let checkpoint_ts = Timestamp::new(r.u64()?);
        let next_file_id = FileId(r.u64()?);
        let entry_count = r.u32()?;
        let mut system = None;
        let mut tables: BTreeMap<TableId, TableComponent> = BTreeMap::new();
        let mut derived: BTreeMap<RepKey, DerivedState> = BTreeMap::new();
        for i in 0..entry_count {
            let at = |e: String| format!("entry {i}: {e}");
            let kind = r.u8().map_err(at)?;
            let kind_version = r.u8().map_err(at)?;
            let len = r.u32().map_err(at)? as usize;
            let bytes = r
                .bytes(len)
                .map_err(|_| at("body_len exceeds the manifest".to_owned()))?;
            if !(KIND_SYSTEM..=KIND_LAST).contains(&kind) {
                return Err(at(format!("unknown kind {kind}")));
            }
            if kind_version != ENTRY_KIND_VERSION {
                return Err(at(format!(
                    "unknown kind_version {kind_version} of kind {kind}"
                )));
            }
            match kind {
                KIND_SYSTEM => {
                    if system.is_some() {
                        return Err(at("more than one system entry".to_owned()));
                    }
                    if i != 0 {
                        return Err(at("system entry not first".to_owned()));
                    }
                    let mut b = Reader::new(bytes);
                    let replay_from = Timestamp::new(b.u64().map_err(at)?);
                    let file = get_file_ref(&mut b).map_err(at)?;
                    b.finish()
                        .map_err(|e| at(format!("body not consumed exactly ({e})")))?;
                    system = Some(SystemEntry {
                        replay_from,
                        file: Some(file),
                    });
                }
                KIND_FULL_STATE | KIND_LSM => {
                    let c = get_component(kind, bytes).map_err(at)?;
                    let table = c.table();
                    if system.is_none() {
                        return Err(at("system entry not first".to_owned()));
                    }
                    if !derived.is_empty() {
                        return Err(at("table entry after a derived entry".to_owned()));
                    }
                    if tables.last_key_value().is_some_and(|(&t, _)| t >= table) {
                        return Err(at(format!(
                            "table entries not strictly ascending by table id ({table})"
                        )));
                    }
                    tables.insert(table, c);
                }
                _ => {
                    let (key, state) = get_derived(kind, bytes).map_err(at)?;
                    if system.is_none() {
                        return Err(at("system entry not first".to_owned()));
                    }
                    if derived.last_key_value().is_some_and(|(&k, _)| k >= key) {
                        return Err(at(format!(
                            "derived entries not strictly ascending by (rep, id) ({key:?})"
                        )));
                    }
                    derived.insert(key, state);
                }
            }
        }
        if r.remaining() != 0 {
            return Err(format!(
                "{} bytes after the last entry (entries not consumed exactly)",
                r.remaining()
            ));
        }
        let system = system.ok_or("system entry missing")?;
        let m = ManifestV2 {
            n,
            checkpoint_ts,
            next_file_id,
            system,
            tables,
            derived,
        };
        m.validate()?;
        Ok(m)
    }

    /// The in-memory rules of [`ManifestV2::decode_checked`] (every rule but the byte-level
    /// ones): recovery checks them on the manifest after the last edit (ADR 0036 decision 4).
    ///
    /// # Errors
    ///
    /// The violated rule.
    pub fn check(&self) -> std::result::Result<(), String> {
        self.validate()
    }

    /// The rules an in-memory manifest can break (every rule but the byte-level ones).
    fn validate(&self) -> std::result::Result<(), String> {
        if self.system.replay_from != self.checkpoint_ts {
            return Err(format!(
                "system replay_from {} differs from checkpoint_ts {}",
                self.system.replay_from, self.checkpoint_ts
            ));
        }
        if self.system.file.is_none() {
            return Err("system entry without a file".to_owned());
        }
        for (&t, c) in &self.tables {
            if c.table() != t {
                return Err(format!("table entry {} keyed as table {t}", c.table()));
            }
            check_component(c)?;
        }
        // Phase 14 invariant P3: a derived point never exceeds the system's, so no truncation
        // can drop a record a derived file needs.
        for (key, state) in &self.derived {
            if let Some(r) = state.replay_from()
                && r > self.checkpoint_ts
            {
                return Err(format!(
                    "derived entry {key:?}: replay_from {r} above checkpoint_ts {}",
                    self.checkpoint_ts
                ));
            }
        }
        let mut seen = std::collections::HashSet::new();
        for (_, f) in self.files() {
            if f.id.0 == 0 {
                return Err("file id 0".to_owned());
            }
            if f.id >= self.next_file_id {
                return Err(format!(
                    "file id {} not below next_file_id {}",
                    f.id.0, self.next_file_id.0
                ));
            }
            if !seen.insert(f.id) {
                return Err(format!("file id {} referenced twice", f.id.0));
            }
        }
        Ok(())
    }

    /// The oldest replay point over the system, table and **persisted** derived components:
    /// WAL replay starts after it, and segments are retained back to it. Derived
    /// `rebuild-required` entries never hold the WAL (ADR 0018 as amended by Phase 14;
    /// Phase 14 invariant P2).
    pub fn min_replay_from(&self) -> Timestamp {
        self.tables
            .values()
            .map(TableComponent::replay_from)
            .chain(self.derived.values().filter_map(DerivedState::replay_from))
            .fold(self.system.replay_from, Timestamp::min)
    }

    /// The highest replay point over the system, table and persisted derived components: a
    /// record at or below it is held by some durable component and cannot be dropped (13a's
    /// `StopBefore` rule; derived points never exceed `checkpoint_ts`, so including them
    /// changes nothing, Phase 14 invariant P3).
    pub fn max_replay_from(&self) -> Timestamp {
        self.tables
            .values()
            .map(TableComponent::replay_from)
            .chain(self.derived.values().filter_map(DerivedState::replay_from))
            .fold(self.system.replay_from, Timestamp::max)
    }

    /// The persisted derived entries (kind 5) with their keys.
    pub fn persisted_derived(&self) -> impl Iterator<Item = (RepKey, &DerivedEntry)> + '_ {
        self.derived
            .iter()
            .filter_map(|(k, s)| s.persisted().map(|e| (*k, e)))
    }

    /// Every file the manifest references with its kind: system, full-state and run files, and
    /// the segment and index files of persisted derived entries (Phase 14: cleanup,
    /// `retire_replaced`, the orphan scan and the "referenced once" rule see them).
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
    }
}

// ---------------------------------------------------------------------------------------------
// Edits
// ---------------------------------------------------------------------------------------------

mod edit;
pub use edit::{EditDecodeError, EditOp, EditUndo, ManifestEdit, edit_frame};

/// How a checkpoint (or a 13b flush or compaction) changes one table's entry. Edits, not whole
/// entries: 13b's flushes and compactions install the same table's entry while a checkpoint
/// writes files, and applying an edit to the entry current at install time never undoes their
/// installs (Phase 13a spec, "Authority trait").
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ComponentEdit {
    /// Full-state: the new entry (only checkpoints write full-state files).
    Replace(TableComponent),
    /// `replay_from = max(replay_from, ts)` and `next_sequence = max(next_sequence, n)`; files
    /// kept. Clean tables (carried forward) and 13b's LSM tables after their memtables up to
    /// `ts` were flushed.
    RaiseReplayFrom {
        /// The checkpoint timestamp.
        ts: Timestamp,
        /// The table's next row sequence at `ts`.
        next_sequence: u64,
    },
    /// An existing LSM entry only (13b; review 13a-2.5; 13b's resolution of the 13a open
    /// item: a table without an entry gets its first entry only from a checkpoint's
    /// `Replace(TableComponent::Lsm)`). Runs the entry already names (by `FileId`) are skipped
    /// (a flush install may have named them between the checkpoint's write and its install);
    /// the others are put at the **front** of their trees' level 0, and must lie in
    /// `(replay_from, ts]` (`min_ts > replay_from`, `max_ts ≤ ts`). Within one edit, each tree's
    /// runs are listed **oldest first** (freeze order), so the newest ends up first in level
    /// 0. If `ts ≥ replay_from`: `replay_from = ts`, `next_sequence = max(.., next_sequence)`,
    /// `live_bytes` = the given value; below it (a newer flush install already moved them)
    /// the three are kept, which requires every run to be skipped.
    AddL0Runs {
        /// New runs with their trees, oldest first per tree (Phase 23 item 6a: one list over
        /// the table's trees).
        runs: Vec<(LsmTreeKind, RunRef)>,
        /// Phase 23: the table's index trees and their states when the edit was made. If `ts`
        /// is at or above the entry's `replay_from` they become the entry's
        /// ([`LsmEntry::merge_indexes`]) before the runs are added; an older edit (a newer
        /// install already raised `replay_from`) leaves them.
        indexes: Vec<(IndexId, IndexTreeState)>,
        /// The freeze point the runs cover.
        ts: Timestamp,
        /// The table's next row sequence at `ts`.
        next_sequence: u64,
        /// The authority's live bytes at `ts`.
        live_bytes: u64,
    },
    /// Phase 23 (ADR 0030 decision 3): an existing LSM entry only; index `index`'s backfill
    /// runs become its tree's last level, and its state `Backfilled`. The tree must exist in
    /// the entry with an empty last level, the runs must be sorted and disjoint, and their
    /// timestamps at or below `replay_from` (the component rules).
    InstallBackfill {
        /// The index.
        index: IndexId,
        /// The runs, sorted by key.
        runs: Vec<RunRef>,
    },
    /// An existing LSM entry only (13b compactions and trivial moves, item 5): in tree `tree`,
    /// the `removed` runs (with their levels) are taken out and `added` is put into `level` (by
    /// key for levels ≥ 1; for level 0 at the place of the first removed level-0 run, the front
    /// if none). `replay_from`, `next_sequence` and `live_bytes` are kept. Stale (a removed run
    /// is not at its level) is an error; the caller also checks `nexdb_lsm`'s deeper staleness
    /// rule (`LevelEdit::is_current`) under the same manifest mutex.
    ApplyLevelEdit {
        /// The tree.
        tree: LsmTreeKind,
        /// Runs removed, with their levels.
        removed: Vec<(usize, FileId)>,
        /// The level the runs are added to.
        level: usize,
        /// Runs added.
        added: Vec<RunRef>,
    },
}

/// One of an LSM entry's trees.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum LsmTreeKind {
    /// The row tree (`RowId → row`).
    Rows,
    /// The key tree (primary key → `RowId`).
    Keys,
    /// Phase 23: an ordered index's tree (`tuple ‖ RowId → RowId`).
    Index(IndexId),
}

impl std::fmt::Display for LsmTreeKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LsmTreeKind::Rows => f.write_str("rows"),
            LsmTreeKind::Keys => f.write_str("keys"),
            LsmTreeKind::Index(i) => write!(f, "index {i}"),
        }
    }
}

/// `tree` with a level edit applied (see [`ComponentEdit::ApplyLevelEdit`]).
fn apply_level_edit(
    tree: &LsmTree,
    removed: &[(usize, FileId)],
    level: usize,
    added: &[RunRef],
) -> std::result::Result<LsmTree, String> {
    if level >= MAX_LSM_LEVELS {
        return Err(format!(
            "output level {level} beyond {}",
            MAX_LSM_LEVELS - 1
        ));
    }
    let mut levels = tree.levels.clone();
    levels.resize_with(MAX_LSM_LEVELS, Vec::new);
    let mut l0_at: Option<usize> = None;
    for (l, id) in removed {
        let runs = levels
            .get_mut(*l)
            .ok_or_else(|| format!("stale edit: removed level {l} beyond the tree"))?;
        let i = runs
            .iter()
            .position(|r| r.file.id == *id)
            .ok_or_else(|| format!("stale edit: run {} is not in level {l}", id.0))?;
        runs.remove(i);
        if *l == 0 {
            l0_at = Some(l0_at.map_or(i, |a| a.min(i)));
        }
    }
    let target = &mut levels[level];
    if level == 0 {
        let at = l0_at.unwrap_or(0);
        target.splice(at..at, added.iter().cloned());
    } else {
        target.extend(added.iter().cloned());
        target.sort_by(|a, b| a.min_key.cmp(&b.min_key));
    }
    let depth = levels
        .iter()
        .rposition(|l| !l.is_empty())
        .map_or(1, |d| d + 1);
    levels.truncate(depth);
    Ok(LsmTree { levels })
}

impl ComponentEdit {
    /// The entry of `table` after applying the edit to `current` (the entry in the manifest
    /// current at install time; `None` for a table without one).
    ///
    /// # Errors
    ///
    /// The reason, if the edit does not fit `current` (a `Replace` with another table or a
    /// non-full-state entry, or over an LSM entry; a raise of a missing entry; L0 runs for a
    /// full-state entry) or the result breaks a component rule (for example a run's `max_ts`
    /// above the new `replay_from`).
    pub fn apply(
        &self,
        table: TableId,
        current: Option<&TableComponent>,
    ) -> std::result::Result<TableComponent, String> {
        let next = match self {
            ComponentEdit::Replace(c) => {
                if c.table() != table {
                    return Err(format!(
                        "Replace of table {table} names table {}",
                        c.table()
                    ));
                }
                if matches!(current, Some(TableComponent::Lsm(_))) {
                    return Err(format!("Replace of LSM table {table}"));
                }
                // 13b: an LSM table's first entry is a checkpoint's creating `Replace`; an
                // existing entry is only ever edited.
                if matches!(c, TableComponent::Lsm(_)) && current.is_some() {
                    return Err(format!(
                        "Replace of table {table} with an LSM entry over an existing entry"
                    ));
                }
                c.clone()
            }
            ComponentEdit::RaiseReplayFrom { ts, next_sequence } => {
                let mut c = current
                    .ok_or_else(|| format!("RaiseReplayFrom of table {table} without an entry"))?
                    .clone();
                let (replay_from, seq) = match &mut c {
                    TableComponent::FullState(e) => (&mut e.replay_from, &mut e.next_sequence),
                    TableComponent::Lsm(e) => (&mut e.replay_from, &mut e.next_sequence),
                };
                *replay_from = (*replay_from).max(*ts);
                *seq = (*seq).max(*next_sequence);
                c
            }
            ComponentEdit::AddL0Runs {
                runs,
                indexes,
                ts,
                next_sequence,
                live_bytes,
            } => {
                let mut e = match current {
                    None => {
                        return Err(format!("AddL0Runs of table {table} without an entry"));
                    }
                    Some(TableComponent::Lsm(e)) => e.clone(),
                    Some(TableComponent::FullState(_)) => {
                        return Err(format!("AddL0Runs to full-state table {table}"));
                    }
                };
                let named: std::collections::HashSet<FileId> =
                    e.runs().map(|r| r.file.id).collect();
                let old = e.replay_from;
                // Below `replay_from` (a flush install moved the entry past `ts` between the
                // checkpoint's write and its install), every run of the edit is already
                // covered by the entry: named there, or compacted into other runs since
                // (review of 13b item 5: a compaction after that flush removed it).
                let covered =
                    |r: &&RunRef| named.contains(&r.file.id) || (*ts < old && r.max_ts <= old);
                let runs: Vec<&(LsmTreeKind, RunRef)> =
                    runs.iter().filter(|(_, r)| !covered(&r)).collect();
                // The runs hold exactly the records in `(old replay_from, ts]` (review of item
                // 1): anything else would be replayed twice or lost.
                if *ts < old && !runs.is_empty() {
                    return Err(format!(
                        "AddL0Runs of table {table} at {ts} below its replay_from {old}"
                    ));
                }
                for (_, run) in &runs {
                    if run.max_ts > *ts {
                        return Err(format!(
                            "AddL0Runs of table {table}: run {} max_ts {} above {ts}",
                            run.file.id.0, run.max_ts
                        ));
                    }
                    if run.min_ts <= old {
                        return Err(format!(
                            "AddL0Runs of table {table}: run {} min_ts {} not above replay_from {old}",
                            run.file.id.0, run.min_ts
                        ));
                    }
                }
                if *ts >= old {
                    e.merge_indexes(indexes);
                }
                // Oldest first: each run goes in front of the newer ones before it.
                for (kind, run) in &runs {
                    let tree = e
                        .tree_mut(*kind)
                        .ok_or_else(|| format!("AddL0Runs of table {table}: no {kind:?} tree"))?;
                    if tree.levels.is_empty() {
                        tree.levels.push(Vec::new());
                    }
                    tree.levels[0].insert(0, run.clone());
                }
                if *ts >= old {
                    e.replay_from = *ts;
                    e.next_sequence = e.next_sequence.max(*next_sequence);
                    e.live_bytes = *live_bytes;
                }
                TableComponent::Lsm(e)
            }
            ComponentEdit::InstallBackfill { index, runs } => {
                let mut e = match current {
                    Some(TableComponent::Lsm(e)) => e.clone(),
                    _ => {
                        return Err(format!(
                            "backfill install of table {table} without an LSM entry"
                        ));
                    }
                };
                let entry = e
                    .indexes
                    .iter_mut()
                    .find(|i| i.index == *index)
                    .ok_or_else(|| {
                        format!("backfill install of table {table}: no index {index} tree")
                    })?;
                entry.tree.levels.resize_with(MAX_LSM_LEVELS, Vec::new);
                if !entry.tree.levels[MAX_LSM_LEVELS - 1].is_empty() {
                    return Err(format!(
                        "backfill install of table {table} index {index}: the last level is not empty"
                    ));
                }
                entry.tree.levels[MAX_LSM_LEVELS - 1] = runs.clone();
                let depth = entry
                    .tree
                    .levels
                    .iter()
                    .rposition(|l| !l.is_empty())
                    .map_or(1, |d| d + 1);
                entry.tree.levels.truncate(depth);
                entry.state = IndexTreeState::Backfilled;
                TableComponent::Lsm(e)
            }
            ComponentEdit::ApplyLevelEdit {
                tree,
                removed,
                level,
                added,
            } => {
                let mut e = match current {
                    Some(TableComponent::Lsm(e)) => e.clone(),
                    Some(TableComponent::FullState(_)) => {
                        return Err(format!("level edit of full-state table {table}"));
                    }
                    None => return Err(format!("level edit of table {table} without an entry")),
                };
                let t = e
                    .tree_mut(*tree)
                    .ok_or_else(|| format!("level edit of table {table}: no {tree:?} tree"))?;
                *t = apply_level_edit(t, removed, *level, added)
                    .map_err(|r| format!("table {table} {tree:?} tree: {r}"))?;
                TableComponent::Lsm(e)
            }
        };
        check_component(&next)?;
        if let TableComponent::Lsm(e) = &next {
            check_lsm_shape(e)?;
        }
        Ok(next)
    }
}

/// The shape rules `nexdb_lsm::Levels` enforces when a version is built (Phase 13b item 4,
/// note 2), checked before an edit is installed (review of 13b item 5): an install the
/// in-memory build or a later recovery would reject is refused instead. Level 0 is strictly
/// ordered by timestamps (each run's `min_ts` above the next, older, run's `max_ts`); levels
/// ≥ 1 do not overlap (checked by [`check_tree`]); no run is named twice.
fn check_lsm_shape(e: &LsmEntry) -> std::result::Result<(), String> {
    let mut seen = std::collections::HashSet::new();
    for (kind, tree) in e.trees() {
        let name = kind.to_string();
        if let Some(l0) = tree.levels.first() {
            for pair in l0.windows(2) {
                if pair[0].min_ts <= pair[1].max_ts {
                    return Err(format!(
                        "LSM table {} {name} tree: level 0 run {} (min_ts {}) not above run {} \
                         (max_ts {})",
                        e.table,
                        pair[0].file.id.0,
                        pair[0].min_ts,
                        pair[1].file.id.0,
                        pair[1].max_ts
                    ));
                }
            }
        }
        for run in tree.runs() {
            if !seen.insert(run.file.id) {
                return Err(format!(
                    "LSM table {}: run {} named twice",
                    e.table, run.file.id.0
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
