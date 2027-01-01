//! The manifest's entry model and its invariants: the entry types, the `check_*` rules and
//! [`ManifestV2::validate`].

use rizzdb_core::{IndexId, TableId, Timestamp};

use super::{LsmTreeKind, MAX_LSM_LEVELS, ManifestV2, REP_RETIRED_PROJECTION};
use crate::files::{FileKind, FileRef};

/// The system component's entry: the catalog history and `next_txn_id` as of `replay_from`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SystemEntry {
    /// Equals the manifest's `checkpoint_ts`.
    pub replay_from: Timestamp,
    /// The `.sys` file; a decoded or encoded entry always has one. Kept as an `Option` for
    /// compatibility after removing the format 1 upgrade path that synthesized entries without files.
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
    /// A decoded or encoded entry always has one. Kept as an `Option` for compatibility after
    /// removing the format 1 upgrade path that synthesized entries without files.
    pub file: Option<FileRef>,
}

/// One run of an LSM tree as the manifest records it: its file and a copy of the run's
/// properties, so a manifest can be checked and compactions planned without opening files.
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

/// An LSM table component.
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
    /// The trees of the table's ordered indexes (including its primary-key index if keyed;
    /// `ADR-0029`, `ADR-0090`), by id. The entry lists exactly the ordered indexes of the table
    /// that are not dropped; one created above `replay_from` may be missing (replay adds it).
    pub indexes: Vec<IndexTreeEntry>,
}

/// The tree of one ordered index in an LSM entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexTreeEntry {
    /// The index.
    pub index: IndexId,
    /// Its build state (docs/internals/indexes-and-segments.md).
    pub state: IndexTreeState,
    /// Its levels.
    pub tree: LsmTree,
}

/// The build state of an index tree in the manifest (docs/internals/indexes-and-segments.md).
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
    /// The table's trees in list order: the row tree, then the index trees by id.
    pub fn trees(&self) -> impl Iterator<Item = (LsmTreeKind, &LsmTree)> {
        std::iter::once((LsmTreeKind::Rows, &self.rows)).chain(
            self.indexes
                .iter()
                .map(|i| (LsmTreeKind::Index(i.index), &i.tree)),
        )
    }

    /// The tree `kind`, if the entry has it.
    pub fn tree(&self, kind: LsmTreeKind) -> Option<&LsmTree> {
        match kind {
            LsmTreeKind::Rows => Some(&self.rows),
            LsmTreeKind::Index(id) => self.indexes.iter().find(|i| i.index == id).map(|i| &i.tree),
        }
    }

    /// The state of index `id`'s tree, if the entry has it.
    pub fn index_state(&self, id: IndexId) -> Option<IndexTreeState> {
        self.indexes.iter().find(|i| i.index == id).map(|i| i.state)
    }

    /// Sets the entry's index trees to `indexes` (by id): a listed tree the entry lacks is
    /// added empty, an unlisted one is removed (a dropped index; its runs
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
            indexes: Vec::new(),
        }
    }

    /// The tree `kind` for an edit, if the entry has it.
    pub fn tree_mut(&mut self, kind: LsmTreeKind) -> Option<&mut LsmTree> {
        match kind {
            LsmTreeKind::Rows => Some(&mut self.rows),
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
    /// Kind 3: LSM runs.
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

/// A derived representation (persisted or rebuilt after recovery): a bitmap index.
/// Per ADR-0035 decision 5, `rep = 1` (a removed column projection) is invalid; kept as
/// an enum so that a later kind can add a variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RepKey {
    /// `rep = 2`.
    Index(IndexId),
}

impl RepKey {
    pub(super) fn encode(self) -> (u8, u32) {
        match self {
            RepKey::Index(id) => (2, id.get()),
        }
    }

    pub(super) fn decode(rep: u8, id: u32) -> std::result::Result<Self, super::ManifestError> {
        match rep {
            REP_RETIRED_PROJECTION => Err(super::ManifestError::RetiredProjectionRep),
            2 => Ok(RepKey::Index(IndexId::new(id))),
            _ => Err(super::ManifestError::Unsupported(
                super::UnsupportedManifestReason::DerivedRep(rep),
            )),
        }
    }

    /// The kind of the representation's persisted file: an index file.
    pub const fn file_kind(self) -> FileKind {
        match self {
            RepKey::Index(_) => FileKind::Index,
        }
    }
}

/// A persisted derived component (kind 5): its file is a valid state of the
/// representation at `replay_from`, and the WAL after `replay_from` is retained for it.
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
    /// Kind 4: no persisted state; rebuilt through handover after recovery
    /// (`state = 1`). Such entries never hold the WAL.
    RebuildRequired,
    /// Kind 5: a persisted file and its replay point; holds the WAL.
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

/// The family of a manifest-registered segmented derived index (`ADR-0083`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum IndexSegmentFamily {
    /// Scalar/banded bitmap & facet index (`tag = 1`).
    Bitmap,
    /// Dynamic JSON path bitmap index (`tag = 2`).
    JsonBitmap,
    /// Full-text inverted index (`tag = 3`).
    Fulltext,
}

impl IndexSegmentFamily {
    /// Persisted tag.
    pub const fn tag(self) -> u8 {
        match self {
            IndexSegmentFamily::Bitmap => 1,
            IndexSegmentFamily::JsonBitmap => 2,
            IndexSegmentFamily::Fulltext => 3,
        }
    }

    /// Family from a persisted tag.
    pub const fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            1 => Some(IndexSegmentFamily::Bitmap),
            2 => Some(IndexSegmentFamily::JsonBitmap),
            3 => Some(IndexSegmentFamily::Fulltext),
            _ => None,
        }
    }
}

/// One immutable segment file of a derived index registered in the manifest (`ADR-0083`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndexSegmentRef {
    /// The `.seg` file (`FileKind::IndexSegment`).
    pub file: FileRef,
    /// `true` for a base segment covering `0..=max_ts`; `false` for a signed delta segment
    /// covering `min_ts..=max_ts`.
    pub is_base: bool,
    /// Smallest commit timestamp covered by this segment (`0` for an initial base).
    pub min_ts: Timestamp,
    /// Largest commit timestamp covered by this segment (`<= entry.replay_from`).
    pub max_ts: Timestamp,
    /// Live row count (for a base segment) or changed row-entry count (for a delta segment),
    /// stored in the manifest so merge policy runs without opening files.
    pub row_count: u64,
}

/// Manifest state of one segmented derived index (`ADR-0083`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexSegmentsEntry {
    /// The index.
    pub index: IndexId,
    /// The table the index belongs to.
    pub table: TableId,
    /// The index family (bitmap, JSON path, or full-text).
    pub family: IndexSegmentFamily,
    /// WAL records with `commit_ts > replay_from` are replayed into the in-memory delta.
    pub replay_from: Timestamp,
    /// At most one base segment (`is_base == true`).
    pub base: Option<IndexSegmentRef>,
    /// Signed delta segments, oldest first, with non-overlapping strictly ascending commit ranges.
    pub deltas: Vec<IndexSegmentRef>,
}

impl IndexSegmentsEntry {
    /// Every `.seg` file referenced by this index (base first, then deltas oldest first).
    pub fn files(&self) -> impl Iterator<Item = (FileKind, FileRef)> + '_ {
        self.base
            .iter()
            .chain(&self.deltas)
            .map(|s| (FileKind::IndexSegment, s.file))
    }

    /// Every segment ref (base first, then deltas oldest first).
    pub fn segments(&self) -> impl Iterator<Item = &IndexSegmentRef> + '_ {
        self.base.iter().chain(&self.deltas)
    }

    /// Validates local invariants of this index's segment list.
    pub(super) fn check(&self) -> std::result::Result<(), super::ManifestError> {
        use super::ManifestError as E;
        if self.replay_from.get() == u64::MAX {
            return Err(E::IndexSegmentsRule {
                index: self.index,
                file_id: None,
                reason: "replay_from at u64::MAX cannot advance",
            });
        }
        if let Some(base) = &self.base {
            if !base.is_base {
                return Err(E::IndexSegmentsRule {
                    index: self.index,
                    file_id: Some(base.file.id),
                    reason: "base segment is marked as delta",
                });
            }
            if base.min_ts > base.max_ts {
                return Err(E::IndexSegmentsRule {
                    index: self.index,
                    file_id: Some(base.file.id),
                    reason: "base segment min_ts > max_ts",
                });
            }
            if base.max_ts > self.replay_from {
                return Err(E::IndexSegmentsRule {
                    index: self.index,
                    file_id: Some(base.file.id),
                    reason: "base segment max_ts > replay_from",
                });
            }
        }
        let mut prev_range = self.base.map(|b| (b.min_ts, b.max_ts));
        for d in &self.deltas {
            if d.is_base {
                return Err(E::IndexSegmentsRule {
                    index: self.index,
                    file_id: Some(d.file.id),
                    reason: "delta segment is marked as base",
                });
            }
            if d.min_ts > d.max_ts {
                return Err(E::IndexSegmentsRule {
                    index: self.index,
                    file_id: Some(d.file.id),
                    reason: "delta segment min_ts > max_ts",
                });
            }
            if d.max_ts > self.replay_from {
                return Err(E::IndexSegmentsRule {
                    index: self.index,
                    file_id: Some(d.file.id),
                    reason: "delta segment max_ts > replay_from",
                });
            }
            if let Some((prev_min, prev_max)) = prev_range {
                // Chunked commits (ADR-0081) can spill multiple derived-index delta segments at
                // the same single commit timestamp; each entry within one commit has a distinct
                // row sequence.
                let same_single_ts =
                    prev_min == prev_max && d.min_ts == d.max_ts && d.min_ts == prev_max;
                if d.min_ts <= prev_max && !same_single_ts {
                    return Err(E::IndexSegmentsRule {
                        index: self.index,
                        file_id: Some(d.file.id),
                        reason: "delta segment min_ts not above previous max_ts",
                    });
                }
            }
            prev_range = Some((d.min_ts, d.max_ts));
        }
        Ok(())
    }
}

/// Atomic manifest edit operation for a single segmented derived index (`ADR-0083`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IndexSegmentsEdit {
    /// Creates or replaces the full [`IndexSegmentsEntry`] (initial build / create / checkpoint).
    Set(IndexSegmentsEntry),
    /// Installs a newly flushed segment (as `base` if `segment.is_base && entry.base.is_none()`,
    /// else appended to `deltas`) and advances `replay_from` to `max(entry.replay_from, replay_from)`.
    /// Creates the entry if absent.
    Flush {
        /// Owning table.
        table: TableId,
        /// Index family.
        family: IndexSegmentFamily,
        /// Newly written immutable segment.
        segment: IndexSegmentRef,
        /// New replay watermark (`>= segment.max_ts`).
        replay_from: Timestamp,
    },
    /// Atomically replaces `removed` segments (each verified present in the current entry) with
    /// `added` (as `base` if `added.is_base`, else inserted into `deltas` in `min_ts` order),
    /// preserving `replay_from`.
    Merge {
        /// File IDs of replaced base/delta segments.
        removed: Vec<crate::files::FileId>,
        /// Replacement merged base or delta segment.
        added: IndexSegmentRef,
    },
    /// Advances `replay_from` without writing a segment (when the index was quiet at checkpoint).
    RaiseReplayFrom {
        /// New replay watermark (`max(current, replay_from)`).
        replay_from: Timestamp,
    },
    /// Removes the index entry on `DROP INDEX` / `DROP TABLE`.
    Remove,
}

/// Checks the rules of one LSM tree of an entry at `replay_from`.
fn check_tree(
    table: TableId,
    kind: LsmTreeKind,
    tree: &LsmTree,
    replay_from: Timestamp,
) -> std::result::Result<(), super::ManifestError> {
    use super::ManifestError as E;
    if !(1..=MAX_LSM_LEVELS).contains(&tree.levels.len()) {
        return Err(E::InvalidLevelCount {
            table: Some(table),
            tree: Some(kind),
            count: tree.levels.len(),
        });
    }
    for (l, level) in tree.levels.iter().enumerate() {
        let level_u8 = u8::try_from(l).expect("l < MAX_LSM_LEVELS fits u8");
        for run in level {
            if run.min_key > run.max_key {
                return Err(E::LsmTreeRule {
                    table,
                    tree: kind,
                    level: Some(level_u8),
                    run_id: Some(run.file.id),
                    reason: "min_key above max_key",
                });
            }
            if run.min_ts > run.max_ts {
                return Err(E::LsmTreeRule {
                    table,
                    tree: kind,
                    level: Some(level_u8),
                    run_id: Some(run.file.id),
                    reason: "min_ts above max_ts",
                });
            }
            if run.max_ts > replay_from {
                return Err(E::LsmTreeRule {
                    table,
                    tree: kind,
                    level: Some(level_u8),
                    run_id: Some(run.file.id),
                    reason: "max_ts above replay_from",
                });
            }
        }
        for pair in level.windows(2) {
            if l == 0 {
                if pair[1].max_ts > pair[0].max_ts {
                    return Err(E::LsmTreeRule {
                        table,
                        tree: kind,
                        level: Some(0),
                        run_id: None,
                        reason: "max_ts increases (not newest first)",
                    });
                }
            } else if pair[0].max_key >= pair[1].min_key {
                return Err(E::LsmTreeRule {
                    table,
                    tree: kind,
                    level: Some(level_u8),
                    run_id: None,
                    reason: "runs not sorted by key or overlapping (max_key ≥ next min_key)",
                });
            }
        }
    }
    Ok(())
}

/// Checks the rules local to one table component.
pub(super) fn check_component(c: &TableComponent) -> std::result::Result<(), super::ManifestError> {
    use super::ManifestError as E;
    if c.replay_from().get() == u64::MAX {
        return Err(E::ComponentEditRule {
            table: c.table(),
            subject: None,
            reason: "replay_from at u64::MAX cannot advance",
        });
    }
    match c {
        TableComponent::FullState(e) => {
            if e.file.is_none() {
                return Err(E::FullStateWithoutFile(e.table));
            }
            Ok(())
        }
        TableComponent::Lsm(e) => {
            for (kind, tree) in e.trees() {
                check_tree(e.table, kind, tree, e.replay_from)?;
            }
            Ok(())
        }
    }
}

/// Manifest entry for one immutable out-of-row `.blb` file (`ADR-0089`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlobEntry {
    /// Owning table (used for table-scoped GC on `DROP TABLE` / `TRUNCATE` / compaction).
    pub table: TableId,
    /// The `.blb` file reference (`FileKind::Blob`).
    pub file: FileRef,
    /// Commit (or bulk-load) timestamp that made this blob file durable.
    pub created_ts: Timestamp,
}

impl ManifestV2 {
    /// The rules an in-memory manifest can break (every rule but the byte-level ones).
    pub(super) fn validate(&self) -> std::result::Result<(), super::ManifestError> {
        use super::ManifestError as E;
        if self.checkpoint_ts.get() == u64::MAX {
            return Err(E::Static("checkpoint_ts at u64::MAX cannot advance"));
        }
        if self.next_file_id.0 == u64::MAX {
            return Err(E::Static("next_file_id at u64::MAX cannot advance"));
        }
        if self.system.replay_from != self.checkpoint_ts {
            return Err(E::SystemReplayFromMismatch {
                system: self.system.replay_from,
                checkpoint_ts: self.checkpoint_ts,
            });
        }
        if self.system.file.is_none() {
            return Err(E::Static("system entry without a file"));
        }
        for (&t, c) in &self.tables {
            if c.table() != t {
                return Err(E::KeyMismatch {
                    what: "table entry",
                    entry_id: u64::from(c.table().get()),
                    key_id: u64::from(t.get()),
                });
            }
            check_component(c)?;
        }
        // A derived point never exceeds the system's, so no truncation
        // can drop a record a derived file needs.
        for (key, state) in &self.derived {
            if let Some(r) = state.replay_from()
                && r > self.checkpoint_ts
            {
                let super::RepKey::Index(index) = *key;
                return Err(E::DerivedReplayAboveCheckpoint {
                    index,
                    replay_from: r,
                    checkpoint_ts: self.checkpoint_ts,
                });
            }
        }
        for (&idx, entry) in &self.index_segments {
            if entry.index != idx {
                return Err(E::KeyMismatch {
                    what: "index segments entry",
                    entry_id: u64::from(entry.index.get()),
                    key_id: u64::from(idx.get()),
                });
            }
            entry.check()?;
        }
        for (&fid, entry) in &self.blobs {
            if entry.file.id != fid {
                return Err(E::KeyMismatch {
                    what: "blob entry",
                    entry_id: entry.file.id.0,
                    key_id: fid.0,
                });
            }
        }
        let mut seen = rizzdb_core::FxSet::new();
        for (_, f) in self.files() {
            if f.id.0 == 0 {
                return Err(E::Static("file id 0"));
            }
            if f.id >= self.next_file_id {
                return Err(E::FileIdOutOfLease {
                    id: f.id,
                    next_file_id: self.next_file_id,
                });
            }
            if !seen.insert(f.id) {
                return Err(E::DuplicateFileId(f.id));
            }
        }
        Ok(())
    }
}

/// The shape rules `rizzdb_lsm::Levels` enforces when a version is built, checked before
/// an edit is installed: an install the
/// in-memory build or a later recovery would reject is refused instead. Level 0 is strictly
/// ordered by timestamps (each run's `min_ts` above the next, older, run's `max_ts`); levels
/// ≥ 1 do not overlap (checked by [`check_tree`]); no run is named twice.
pub(super) fn check_lsm_shape(e: &LsmEntry) -> std::result::Result<(), super::ManifestError> {
    use super::ManifestError as E;
    let mut seen = rizzdb_core::FxSet::new();
    for (kind, tree) in e.trees() {
        if let Some(l0) = tree.levels.first() {
            for pair in l0.windows(2) {
                let same_single_ts = pair[0].min_ts == pair[0].max_ts
                    && pair[1].min_ts == pair[1].max_ts
                    && pair[0].min_ts == pair[1].max_ts;
                if pair[0].min_ts <= pair[1].max_ts && !same_single_ts {
                    return Err(E::LsmL0Overlap {
                        table: e.table,
                        tree: kind,
                        newer_id: pair[0].file.id,
                        newer_min_ts: pair[0].min_ts,
                        older_id: pair[1].file.id,
                        older_max_ts: pair[1].max_ts,
                    });
                }
            }
        }
        for run in tree.runs() {
            if !seen.insert(run.file.id) {
                return Err(E::LsmDuplicateRun {
                    table: e.table,
                    run_id: run.file.id,
                });
            }
        }
    }
    Ok(())
}
