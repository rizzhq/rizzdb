//! Recovery v2 (ADR-0002, docs/internals/mvcc-and-transactions.md, docs/internals/storage-and-wal.md).
//!
//! `rizzdb-log` plans and replays; the caller (the engine, or the test support's
//! `MirroredDurable` through `FullStateTarget`) opens the components and re-persists:
//!
//! 1. [`plan`]: choose the newest valid manifest, load and verify the system component, check
//!    the table and derived entries against the catalog history, read pending loss reports. A
//!    manifest of another format is refused with `UnsupportedFormat`; a directory
//!    without a valid manifest that holds data with `ManifestMissing`.
//! 2. The caller opens its components; [`extend_lease_before_replay`] installs the pre-replay
//!    lease extension (review 13a-2.4).
//! 3. [`replay`]: stream the WAL one segment at a time from `min_replay_from + 1` into a
//!    [`ReplayTarget`], with the meta rules, the catalog history checks and the target's
//!    row-level rules; [`InvalidRecordPolicy`] decides what a failing record does.
//! 4. The caller ends replay and re-persists.
//! 5. [`finish`]: the loss report side file and the quarantine of a truncated suffix, the
//!    fresh WAL segment, and the orphan cleanup.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rizzdb_core::{Error, Key, Result, Row, RowId, TableDef, TableId, Timestamp, TxnId, Value};

use crate::checkpoint::{Checkpointer, holds_data};
use crate::codec::{Reader, Writer};
#[cfg(feature = "testing")]
use crate::components::TableFileReader;
use crate::components::read_system_file;
use crate::files::{FILE_ID_LEASE, corrupted, parse_file_name};
use crate::history::CatalogHistory;
#[cfg(feature = "testing")]
use crate::manifest::TableComponent;
use crate::manifest::{
    ManifestV2, RepKey, manifest_name, newest_valid_manifest, parse_manifest_name,
};
use crate::meta::DurableMeta;
#[cfg(feature = "testing")]
use crate::probe::{Phase, mark};
use crate::record::{CatalogChange, CommitRecord, Record};
#[cfg(feature = "testing")]
use crate::state::{DurableState, TableState};
use crate::vfs::Vfs;
use crate::wal::{
    HEADER_LEN, SegmentList, WalReader, WalWriter, list_segments, parse_segment_name,
    segment_format_error,
};

/// What recovery found and did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    /// Number of WAL records replayed after the components' replay points.
    pub replayed: usize,
    /// The last segment ended in a torn frame or header.
    pub torn_tail: bool,
    /// Trailing bytes discarded from the last WAL segment due to a torn header or torn frame
    /// (`docs/internals/storage-and-wal.md`).
    pub discarded_tail_bytes: u64,
    /// Valid WAL frames after an accepted tear (a torn group of never-durable frames, ADR-0023
    /// decision 5), dropped with it. The re-persist installs a manifest at the tear, and the
    /// fresh segment replaces the one after it, before any new commit.
    pub lost_after_tear: u64,
    /// Whether recovery re-persisted (wrote component files and a manifest).
    pub checkpointed: bool,
    /// Files newer than the chosen manifest, left in place: manifests numbered above it and
    /// id-named files with an id at or above its `next_file_id`.
    pub newer_files: Vec<String>,
    /// The oldest replay point of the chosen manifest's components.
    pub min_replay_from: Timestamp,
    /// Components of the chosen manifest: the system component, the table components and the
    /// persisted derived components (kind 5; `rebuild-required` entries are not
    /// components with state).
    pub components: usize,
    /// Orphans (unreferenced id-named files below `next_file_id`) recovery deleted.
    pub orphans_deleted: Vec<String>,
    /// Orphans recovery left: a manifest numbered above the chosen one exists, or recovery
    /// wrote no manifest (the next recovery that writes one deletes them).
    pub orphans_kept: Vec<String>,
    /// The loss of a stop-before recovery ([`InvalidRecordPolicy::StopBefore`]), from this
    /// recovery or from a pending side file of an earlier one that crashed during the
    /// quarantine. Never silent: reported until a recovery acknowledges it.
    pub truncated: Option<Truncation>,
    /// Acknowledged loss reports (`lost-*.done`) and quarantined WAL segments (`lost-*.wal`) in
    /// the directory: listed only.
    pub lost_files: Vec<String>,
    /// Spills skipped during replay because the pre-replay lease ran out (13b; always 0 in
    /// 13a, which has no spilling component).
    pub spill_lease_exhausted: u64,
    /// Representations loaded from their persisted files and attached at open. Filled by the
    /// engine.
    pub derived_loaded: Vec<RepKey>,
    /// Representations rebuilt through the handover after open, with a human-readable diagnostic
    /// reason. Filled by the engine.
    pub derived_rebuilt: Vec<(RepKey, String)>,
    /// Typed cause for each entry in [`Self::derived_rebuilt`] so callers (such as offline
    /// verification) distinguish I/O failures, corruption, and normal rebuilds without parsing
    /// diagnostic strings (`docs/internals/storage-and-wal.md`).
    pub derived_rebuild_kinds: Vec<(RepKey, DerivedRebuildKind)>,
    /// Bytes of segment and index files read by the loads.
    pub derived_bytes_read: u64,
    /// Bytes of segment and index files written by the re-persist.
    pub derived_bytes_written: u64,
    /// Loaded dirty-set rows of indexes settled at the end of replay.
    pub settle_rows: u64,
    /// Time spent loading derived files, in nanoseconds.
    pub load_nanos: u64,
    /// Time spent settling loaded dirty sets, in nanoseconds.
    pub settle_nanos: u64,
}

/// Typed cause of a derived-index rebuild during recovery (`docs/internals/storage-and-wal.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DerivedRebuildKind {
    /// Persisted segment file was missing or corrupted on disk.
    Corrupted,
    /// Reading a persisted segment failed with an underlying VFS I/O error.
    IoError,
    /// Non-error rebuild (loading disabled, missing manifest entry, or created in WAL tail).
    Normal,
}

/// What a stop-before recovery lost.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Truncation {
    /// The commit timestamp of the first record that failed validation; the recovered state
    /// is at `first_lost − 1`.
    pub first_lost: Timestamp,
    /// The highest commit timestamp of a CRC-valid frame from `first_lost` on.
    pub last_lost: Timestamp,
    /// CRC-valid frames from `first_lost` on, the failing record included.
    pub records_lost: u64,
    /// The failing record ([`Record::describe`]).
    pub record: String,
    /// The violated rule.
    pub rule: String,
}

/// What recovery does with a record that fails validation (a meta rule, the catalog history
/// or a row-level rule). Frame, header, density and segment-order failures are storage faults
/// and always fail recovery.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InvalidRecordPolicy {
    /// Recovery fails with `WalCorrupted` naming the record and the rule (the default).
    #[default]
    Fail,
    /// **Loses acknowledged commits.** For an operator who accepts that loss to get a database
    /// that opens (ADR-0017 amendment 8 follow-up): recovery stops before the first failing
    /// record, recovers the state at `commit_ts − 1`, reports the loss
    /// ([`RecoveryReport::truncated`]), re-persists, writes a `lost-<first_lost>-<k>.report`
    /// side file and moves the WAL suffix aside (`lost-<first_lost>-<segment_ts>-<k>.wal`,
    /// never read again). A failing record older than a durable component's replay point
    /// fails recovery as under `Fail`.
    StopBefore,
}

/// The superseded version of a replayed mutation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedPrev {
    /// The superseded version's encoded length (`row_len`).
    pub len: u32,
    /// Its encoded primary key (docs/internals/storage-and-wal.md), or `None` for a table without a primary key.
    pub key: Option<Key>,
    /// The version's commit timestamp (a patch's `base_ts` must equal it, docs/internals/storage-and-wal.md
    /// decision 2). Replay's row lookups fill it; the commit path's prevs carry
    /// `Timestamp::ZERO` (nothing reads it there).
    pub ts: Timestamp,
    /// The version's row, kept by [`validate_commit_rows`] for a patch (its base)
    /// and for every mutation of a table whose lookup says [`RowLookup::keep_row`] (for
    /// the old entries of its ordered indexes), `None` otherwise.
    pub row: Option<Row>,
}

/// What [`validate_commit_rows`] resolves for a valid record: per mutation, the superseded
/// version and, for a patch, its after-image.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolvedRows {
    /// Per mutation, the superseded version (`None` for an insert or a skipped table).
    pub prevs: Vec<Option<OwnedPrev>>,
    /// Per mutation, a patch's resolved after-image (`None` for a put, a delete, a skipped
    /// table, and every mutation of a record applied only for derived components).
    pub images: Vec<Option<Row>>,
}

impl ResolvedRows {
    /// The resolution of a record of `n` mutations that no table applies (derived-only
    /// replay): no prevs, no images.
    pub fn none(n: usize) -> Self {
        Self {
            prevs: vec![None; n],
            images: vec![None; n],
        }
    }
}

/// A patch's after-image: `base` conformed to `def` (the definition at the record's catalog
/// version), with `slots` replaced.
pub fn patch_image(def: &TableDef, base: &Row, slots: &[(rizzdb_core::ColumnId, Value)]) -> Row {
    let conformed = def.conform(base);
    let mut values = conformed.values().to_vec();
    for (c, v) in slots {
        values[c.index()] = v.clone();
    }
    if !conformed.has_blobs() {
        return Row::new(values);
    }
    let blobs: Vec<_> = conformed
        .blobs()
        .iter()
        .copied()
        .filter(|(s, _, _)| !slots.iter().any(|(c, _)| c.get() == *s))
        .collect();
    Row::with_blobs(values, blobs)
}

/// The row reads of [`validate_commit_rows`]: a table's state at `ts − 1` (every table the
/// record applies to has had every record below `ts` applied). Implemented by
/// `DurableState` (its live rows) and by the engine's replay target (its authorities).
pub trait RowLookup {
    /// The read error (`Infallible` for an in-memory state; 13b's reads may fail).
    type Error;
    /// The definition of `table`, a table of the catalog at `ts − 1`.
    fn def(&self, table: TableId) -> &TableDef;
    /// The live version of row `id` of `table` at `ts − 1`, as the superseded version an update
    /// or delete of it carries (`row_len`, primary key, the version's commit timestamp and its
    /// row); `None` if the row is not live.
    ///
    /// # Errors
    ///
    /// The read's error.
    fn live(
        &self,
        table: TableId,
        id: RowId,
    ) -> std::result::Result<Option<OwnedPrev>, Self::Error>;
    /// Whether a live row of `table` holds `key` at `ts − 1`.
    ///
    /// # Errors
    ///
    /// The read's error.
    fn key_taken(&self, table: TableId, key: &Key) -> std::result::Result<bool, Self::Error>;
    /// Whether `table`'s storage applies updates and deletes (the engine's append-only
    /// columnar test authority does not); an update or delete of such a table violates a
    /// row-level rule.
    fn supports_updates(&self, table: TableId) -> bool {
        let _ = table;
        true
    }
    /// Whether [`validate_commit_rows`] keeps the
    /// superseded version's row ([`OwnedPrev::row`]) for a put or delete of `table`, not only
    /// for a patch. The engine's replay target keeps it for a table with ordered indexes,
    /// whose deltas need the old entries. The default keeps none.
    fn keep_row(&self, table: TableId) -> bool {
        let _ = table;
        false
    }
}

/// The row-level rules of a commit record for the mutations
/// whose table `applies`, against `lookup` at `ts − 1` **with the record's own context**: no
/// delete of a missing row, no primary key change, no update or delete of an insert-only table,
/// no duplicate primary key, where a key freed by a delete in the record may be inserted by
/// another of its mutations and two puts of one new key are a duplicate (naming the second).
/// The meta rules must have passed. The one implementation shared by
/// `DurableState::validate`, the `FullStateTarget` and the engine's replay target, so their
/// verdicts are identical.
///
/// A patch (docs/internals/storage-and-wal.md) needs a live row (else "patch of a missing row") whose version
/// is the one it names (else "patch of another version"); its after-image is resolved from that
/// version ([`patch_image`]).
///
/// Returns the superseded versions and the patches' after-images ([`ResolvedRows`]), or the
/// violated rule naming the mutation (table, `RowId`, key).
/// Cross-sub-batch primary-key state carried across slices of one chunked commit (`ADR-0081`)
/// so a delete in an earlier sub-batch frees its PK for a later insert, and duplicate new PKs
/// across sub-batches are rejected.
#[derive(Debug, Default)]
pub struct ChunkPkState {
    removed: BTreeMap<TableId, BTreeSet<Key>>,
    seen: BTreeSet<(TableId, Key)>,
}

/// Validates a single commit record against `lookup` at `commit_ts - 1`.
///
/// # Errors
///
/// The outer error is a failed read of `lookup`.
pub fn validate_commit_rows<L: RowLookup + ?Sized>(
    c: &CommitRecord,
    applies: impl Fn(TableId) -> bool,
    lookup: &L,
) -> std::result::Result<std::result::Result<ResolvedRows, crate::ReplayValidationError>, L::Error>
{
    let mut state = ChunkPkState::default();
    validate_chunked_rows(c, applies, lookup, &mut state)
}

/// Like [`validate_commit_rows`], accumulating freed and inserted primary keys in `pk_state`
/// across multiple sub-batches of the same chunked commit (`ADR-0081`).
///
/// # Errors
///
/// The outer error is a failed read of `lookup`.
pub fn validate_chunked_rows<L: RowLookup + ?Sized>(
    c: &CommitRecord,
    applies: impl Fn(TableId) -> bool,
    lookup: &L,
    pk_state: &mut ChunkPkState,
) -> std::result::Result<std::result::Result<ResolvedRows, crate::ReplayValidationError>, L::Error>
{
    use crate::ReplayValidationError as E;
    use crate::meta::mutation_at;
    use crate::record::MutationOp;
    let mut prevs = Vec::with_capacity(c.mutations.len());
    let mut images = vec![None; c.mutations.len()];
    let mut added = Vec::new();
    for (i, m) in c.mutations.iter().enumerate() {
        if !applies(m.table) {
            prevs.push(None);
            continue;
        }
        let def = lookup.def(m.table);
        let mut existing = lookup.live(m.table, m.row_id)?;
        if existing.is_some() && !lookup.supports_updates(m.table) {
            let what = match m.op {
                MutationOp::Patch { .. } => "patch",
                MutationOp::Put(_) | MutationOp::Delete => "update or delete",
            };
            return Ok(Err(E::Detail(format!(
                "{}: {what} of a row of an insert-only table",
                mutation_at(def, m, None)
            ))));
        }
        match (&m.op, &existing) {
            (MutationOp::Put(row), Some(old))
                if def.has_primary_key() && def.key_of(row) != old.key =>
            {
                let old_disp = old
                    .key
                    .as_ref()
                    .map_or_else(|| "none".to_owned(), |k| k.display(def));
                return Ok(Err(E::Detail(format!(
                    "{}: primary key changed (was {old_disp})",
                    mutation_at(def, m, None),
                ))));
            }
            (MutationOp::Put(_), Some(_)) => {}
            (MutationOp::Put(_), None) => added.push(i),
            (MutationOp::Delete, Some(old)) => {
                if let Some(old_key) = &old.key {
                    pk_state
                        .removed
                        .entry(m.table)
                        .or_default()
                        .insert(old_key.clone());
                }
            }
            (MutationOp::Delete, None) => {
                return Ok(Err(E::Detail(format!(
                    "{}: delete of a missing row",
                    mutation_at(def, m, None)
                ))));
            }
            (MutationOp::Patch { .. }, None) => {
                return Ok(Err(E::Detail(format!(
                    "{}: patch of a missing row",
                    mutation_at(def, m, None)
                ))));
            }
            (MutationOp::Patch { base_ts, slots }, Some(old)) => {
                if *base_ts != old.ts {
                    let key_part = old
                        .key
                        .as_ref()
                        .map_or_else(String::new, |k| format!(", key {}", k.display(def)));
                    return Ok(Err(E::Detail(format!(
                        "table {} {:?}, {:?}{key_part}: patch of another version (base_ts {base_ts}, live version at {})",
                        def.id,
                        def.name.display_sql(),
                        m.row_id,
                        old.ts
                    ))));
                }
                // `RowLookup::live` returns the row; a lookup that does not is refused as a
                // rule, not a panic in recovery (review of items 8–9, finding 3).
                let Some(base) = old.row.as_ref() else {
                    return Ok(Err(E::Detail(format!(
                        "{}: patch whose base row the lookup did not return",
                        mutation_at(def, m, None)
                    ))));
                };
                images[i] = Some(patch_image(def, base, slots));
            }
        }
        if let Some(old) = existing.as_mut()
            && !matches!(m.op, MutationOp::Patch { .. })
            && !lookup.keep_row(m.table)
        {
            old.row = None;
        }
        prevs.push(existing);
    }
    for i in added {
        let m = &c.mutations[i];
        let def = lookup.def(m.table);
        let MutationOp::Put(row) = &m.op else {
            continue;
        };
        let Some(key) = def.key_of(row) else {
            continue;
        };
        let freed = pk_state
            .removed
            .get(&m.table)
            .is_some_and(|r| r.contains(&key));
        let taken = !freed && lookup.key_taken(m.table, &key)?;
        if taken || !pk_state.seen.insert((m.table, key)) {
            return Ok(Err(E::Detail(format!(
                "{}: duplicate primary key",
                mutation_at(def, m, None)
            ))));
        }
    }
    Ok(Ok(ResolvedRows { prevs, images }))
}

/// The receiver of replayed records: the engine's authorities, or a `FullStateTarget`.
///
/// **Routing**: a commit record at `ts` is validated iff
/// some mutation's table has `replay_from < ts`, and applied iff that holds or some
/// mutation's table has [`ReplayTarget::derived_replay_from`] `< ts`; a record applied only for
/// derived components gets `prevs` that are all `None` (each of its records is at or below its
/// table's `replay_from`, so it was validated when the table applied it).
pub trait ReplayTarget {
    /// The `replay_from` of `table`'s component, or `None` if it has none yet.
    fn replay_from(&self, table: TableId) -> Option<Timestamp>;

    /// The lowest `replay_from` of the persisted derived components (indexes loaded from
    /// kind 5 entries) over `table`, if any. The default, `None`, is for
    /// targets without derived components (`FullStateTarget`, test targets).
    fn derived_replay_from(&self, table: TableId) -> Option<Timestamp> {
        let _ = table;
        None
    }

    /// A replayed `CreateTable` at `ts` for a table the manifest does not name: create an empty
    /// component with `replay_from = ts` (docs/internals/storage-and-wal.md).
    ///
    /// # Errors
    ///
    /// The target's errors (recovery fails with them).
    fn create_table(&mut self, def: &TableDef, ts: Timestamp) -> Result<()>;

    /// A replayed `AlterTable` at `ts`; `def` is the table's definition from `ts`
    /// on (the history took the record).
    ///
    /// # Errors
    ///
    /// The target's errors (recovery fails with them).
    fn alter_table(&mut self, def: &TableDef, ts: Timestamp) -> Result<()>;

    /// A replayed `CreateIndex` of an ordered index at `ts` (above the checkpoint;
    /// the target attaches indexes the checkpoint's catalog holds when it opens). Default:
    /// nothing (targets without ordered indexes).
    ///
    /// # Errors
    ///
    /// The target's errors (recovery fails with them).
    fn create_index(&mut self, def: &rizzdb_core::IndexDef, ts: Timestamp) -> Result<()> {
        let _ = (def, ts);
        Ok(())
    }

    /// A replayed `DropIndex` at `ts` (above the checkpoint). Default: nothing.
    fn drop_index(&mut self, index: rizzdb_core::IndexId, ts: Timestamp) {
        let _ = (index, ts);
    }

    /// A replayed `DropTable` at `ts` (above the checkpoint). Default: nothing.
    fn drop_table(&mut self, table: TableId, ts: Timestamp) {
        let _ = (table, ts);
    }

    /// Row-level rules of the mutations of `record` whose table has `replay_from < ts`, against
    /// the table state at `ts − 1` **with the record's own context** (review 13a-3): a key freed
    /// by a delete in this record may be inserted by another of its mutations; two puts of one
    /// new key in one record are a duplicate even though neither is visible at `ts − 1`.
    ///
    /// # Errors
    ///
    /// Outer: a read failed (I/O, corruption); recovery fails with it, whatever the policy.
    /// Inner: `Ok(rows)` ([`ResolvedRows`]: per mutation the superseded version and a patch's
    /// after-image), or
    /// `Err(rule)` naming the mutation (table, `RowId`, key) and the rule.
    fn validate(
        &mut self,
        ts: Timestamp,
        record: &CommitRecord,
    ) -> Result<std::result::Result<ResolvedRows, crate::ReplayValidationError>>;

    /// Like [`Self::validate`], carrying cross-sub-batch primary-key state across slices of one
    /// chunked commit (`ADR-0081`).
    fn validate_chunk(
        &mut self,
        ts: Timestamp,
        record: &CommitRecord,
        pk_state: &mut ChunkPkState,
    ) -> Result<std::result::Result<ResolvedRows, crate::ReplayValidationError>> {
        let _ = pk_state;
        self.validate(ts, record)
    }

    /// Applies the mutations of `record` that belong to tables whose `replay_from < ts`
    /// (the LSM target may flush inline here, hence `Result`), and gives the record to the
    /// derived components whose `replay_from < ts` (`prevs` are all `None` when no
    /// table applies).
    ///
    /// # Errors
    ///
    /// The target's errors (recovery fails with them).
    fn apply(&mut self, record: &CommitRecord, rows: &ResolvedRows) -> Result<()>;

    /// Called once before streaming the batches of a validated chunked commit at `ts` (`ADR-0081`)
    /// so LSM/derived targets can drain pre-commit memtables and stage direct L0 runs.
    ///
    /// # Errors
    ///
    /// The target's errors (recovery fails with them).
    fn begin_chunked_commit(&mut self, ts: Timestamp) -> Result<()> {
        let _ = ts;
        Ok(())
    }

    /// Called once after all batches of a chunked commit at `ts` have been applied (`ADR-0081`)
    /// so targets finalize and stage their L0 runs.
    ///
    /// # Errors
    ///
    /// The target's errors (recovery fails with them).
    fn finish_chunked_commit(&mut self, ts: Timestamp) -> Result<()> {
        let _ = ts;
        Ok(())
    }
}

/// A pending loss report found by [`plan`]: `lost-<first_lost>-<k>.report`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingReport {
    name: String,
    k: u64,
    truncation: Truncation,
}

/// Steps 1–2 of docs/internals/storage-and-wal.md's recovery: the chosen manifest, the system component and what the
/// rest of recovery needs.
#[derive(Clone, Debug)]
pub struct RecoveryPlan {
    /// The chosen manifest.
    pub manifest: ManifestV2,
    /// The catalog history from the system file; [`replay`] extends it with the replayed
    /// catalog records.
    pub history: CatalogHistory,
    /// The next transaction id from the system file.
    pub next_txn_id: TxnId,
    /// A `MANIFEST-*` numbered above the chosen one exists.
    pub newer_manifest_exists: bool,
    /// Those names; this process never deletes them (review 13a-7).
    pub kept_manifests: Vec<String>,
    /// Filled as recovery proceeds.
    pub report: RecoveryReport,
    /// The sorted directory listing at plan time.
    names: Vec<String>,
    /// Bytes after the segment headers of the segments replay will read.
    replay_bytes: u64,
    pending: Vec<PendingReport>,
    /// Pending report names that do not decode (a crash while writing one): removed by
    /// [`finish`] (no quarantine had started).
    torn_reports: Vec<String>,
}

impl RecoveryPlan {
    /// The sorted directory listing taken by [`plan`].
    pub fn names(&self) -> &[String] {
        &self.names
    }

    /// Bytes after the segment headers of the WAL segments [`replay`] will read (an upper
    /// bound of the replayed records' bytes).
    pub fn replay_bytes(&self) -> u64 {
        self.replay_bytes
    }

    /// The checkpointer recovery and the process continue with: based on the chosen manifest
    /// with allocations above every id on disk. The kept manifests are never deleted by it. It
    /// deletes nothing before its first install.
    pub fn checkpointer(&self, vfs: Arc<dyn Vfs>) -> Checkpointer {
        let mut c = Checkpointer::recovered(vfs, self.manifest.clone(), &self.names);
        c.set_kept_manifests(self.kept_manifests.iter().cloned());
        c
    }

    /// The size of the pre-replay lease:
    /// `FILE_ID_LEASE + 4 × ⌈replay_bytes / spill_unit⌉ + (persisted derived entries)`
    /// (the spill term only with a spilling component; the re-persist writes at most one file
    /// per persisted representation), or `None` when no extension is written: when replay
    /// reads no record bytes (a clean reopen writes nothing).
    pub fn pre_replay_lease(&self, spill_unit: Option<u64>) -> Option<u64> {
        if self.replay_bytes == 0 {
            return None;
        }
        let spills = spill_unit
            .filter(|u| *u > 0)
            .map_or(0, |u| self.replay_bytes.div_ceil(u).saturating_mul(4));
        let derived = self.manifest.persisted_derived().count() as u64;
        Some(FILE_ID_LEASE.saturating_add(spills).saturating_add(derived))
    }

    /// The meta state at the chosen manifest's `checkpoint_ts`: the history's catalog there,
    /// `next_txn_id` from the system component, every table's `next_sequence` from its entry.
    pub fn meta_at_checkpoint(&self) -> DurableMeta {
        let mut meta = self.history.meta_at(self.manifest.checkpoint_ts);
        meta.next_txn_id = self.next_txn_id;
        for (t, c) in &self.manifest.tables {
            if let Some(m) = meta.tables.get_mut(t) {
                m.next_sequence = c.next_sequence();
            }
        }
        meta
    }
}

/// Step 1 of recovery: lists the directory, chooses the newest valid
/// manifest, records newer manifests and files, and opens and verifies the system file (`FileRef` checks, `body_crc`, decode rules, `replay_from == checkpoint_ts`) and checks
/// the entries against the history: every table the history created at or before
/// `checkpoint_ts` has a table entry with `replay_from` at or above its creation, every table
/// entry is such a table, and every bitmap index has exactly one derived entry, kind 4
/// or 5 (and no other derived entry exists), a kind 5 entry with `replay_from` at or above
/// the representation's creation. Pending loss reports are read.
///
/// A manifest of another format, older or newer, is refused in the newest valid one's place
/// (on its magic alone; format byte 0 only with a valid CRC, else it is torn:
/// [`ManifestV2::decode_outcome`]), and nothing is read past it. Without a valid
/// manifest, a directory that holds data ([`holds_data`]) is `ManifestMissing`, without
/// replaying. Every WAL segment the replay will read is classified here, before recovery writes
/// anything (`replay_bytes`): one of another format is refused; covered ones are skipped
/// unread.
///
/// # Errors
///
/// `ManifestMissing` / `NotADatabase` (docs/internals/mvcc-and-transactions.md, with the extended `holds_data`);
/// `UnsupportedFormat` naming the file for a manifest of another format, and for the first WAL
/// segment the replay will read whose header is of another format (older, newer or P0);
/// `Unsupported` for a newer binary's manifest, naming the file; `CheckpointCorrupted` naming
/// the file or the manifest and the failed check; I/O errors.
pub fn plan(vfs: &Arc<dyn Vfs>) -> Result<RecoveryPlan> {
    plan_cancellable(vfs, &|| Ok(()))
}

/// Cooperative-cancel variant of [`plan`], polling `check_cancel` between directory listing,
/// manifest scan, `.sys` decode, entry checks, WAL sizing, and report reads.
pub fn plan_cancellable(
    vfs: &Arc<dyn Vfs>,
    check_cancel: &dyn Fn() -> Result<()>,
) -> Result<RecoveryPlan> {
    check_cancel()?;
    let fs = vfs.as_ref();
    let names = fs.list()?;
    check_cancel()?;
    let chosen = match newest_valid_manifest(fs, &names)? {
        Some(m) => m,
        None if holds_data(fs, &names)? => return Err(Error::ManifestMissing),
        None => return Err(Error::NotADatabase),
    };
    check_cancel()?;
    let n = chosen.n;
    let kept_manifests: Vec<String> = names
        .iter()
        .filter(|x| parse_manifest_name(x).is_some_and(|k| k > n))
        .cloned()
        .collect();
    let mut newer_files = kept_manifests.clone();
    let manifest = chosen;
    let name = manifest_name(manifest.n);
    let file = manifest
        .system
        .file
        .ok_or_else(|| corrupted(&name, "system entry without a file"))?;
    let system = read_system_file(fs, &names, &file, manifest.checkpoint_ts)?;
    check_cancel()?;
    check_entries(&manifest, &system.history)?;
    newer_files.extend(
        names
            .iter()
            .filter(|x| parse_file_name(x).is_some_and(|(id, _)| id >= manifest.next_file_id))
            .cloned(),
    );
    let (history, next_txn_id) = (system.history, system.next_txn_id);
    newer_files.sort();
    newer_files.dedup();
    check_cancel()?;
    let replay_bytes = replay_bytes(fs, manifest.min_replay_from())?;
    check_cancel()?;
    let (pending, torn_reports, lost_files) = read_reports(fs, &names)?;
    let report = RecoveryReport {
        newer_files,
        min_replay_from: manifest.min_replay_from(),
        components: 1 + manifest.tables.len() + manifest.persisted_derived().count(),
        truncated: pending.first().map(|p| p.truncation.clone()),
        lost_files,
        ..RecoveryReport::default()
    };
    Ok(RecoveryPlan {
        manifest,
        history,
        next_txn_id,
        newer_manifest_exists: !kept_manifests.is_empty(),
        kept_manifests,
        report,
        names,
        replay_bytes,
        pending,
        torn_reports,
    })
}

/// The entry checks of [`plan`] (recovery step 2's catalog rules, done once for every caller).
fn check_entries(m: &ManifestV2, history: &CatalogHistory) -> Result<()> {
    let name = manifest_name(m.n);
    let fail = |reason: String| Err(corrupted(&name, reason));
    let catalog = history.meta_at(m.checkpoint_ts);
    for (t, meta) in &catalog.tables {
        if catalog.lifecycle.table_dropped.contains_key(t) {
            // A dropped table's entry leaves the manifest on the next checkpoint
            // (`EditOp::RemoveTable`), and may still be present if the manifest preceded it.
            continue;
        }
        match m.tables.get(t) {
            None => return fail(format!("table {t} of the catalog has no entry")),
            Some(c) if c.replay_from() < meta.created_at => {
                return fail(format!(
                    "table {t}: replay_from {} before its creation at {}",
                    c.replay_from(),
                    meta.created_at
                ));
            }
            Some(_) => {}
        }
    }
    if let Some(t) = m.tables.keys().find(|t| !catalog.tables.contains_key(t)) {
        return fail(format!(
            "entry for table {t}, which the catalog does not have"
        ));
    }
    // Every bitmap index of the catalog with its creation timestamp. Dropped ones have none (the
    // drop's next install removes it), and ordered indexes are authority, part of their table's
    // entry (ADR-0029 decision 1). Under `ADR-0083`, bitmap indexes live in `m.index_segments`
    // (kind 6) rather than `m.derived` (kind 5); legacy `m.derived` entries remain valid until
    // kind 5 is retired.
    let reps: BTreeMap<RepKey, Timestamp> = catalog
        .bitmap_indexes()
        .map(|(&id, (_, created))| (RepKey::Index(id), *created))
        .collect();
    if let Some(r) = reps.keys().find(|r| {
        let RepKey::Index(id) = **r;
        !m.derived.contains_key(r) && !m.index_segments.contains_key(&id)
    }) {
        return fail(format!("{r:?} of the catalog has no derived entry"));
    }
    if let Some(r) = m.derived.keys().find(|r| !reps.contains_key(r)) {
        return fail(format!(
            "derived entry {r:?}, which the catalog does not have"
        ));
    }
    // A persisted state cannot predate its representation (a manifest-structure
    // violation, not a derived content failure).
    for (key, e) in m.persisted_derived() {
        let Some(&created) = reps.get(&key) else {
            return fail(format!(
                "derived entry {key:?}, which the catalog does not have"
            ));
        };
        if e.replay_from < created {
            return fail(format!(
                "derived entry {key:?}: replay_from {} before its creation at {created}",
                e.replay_from
            ));
        }
    }
    for (&idx_id, e) in &m.index_segments {
        if let Some(&created) = reps.get(&RepKey::Index(idx_id))
            && e.replay_from < created
        {
            return fail(format!(
                "index_segments entry {idx_id}: replay_from {} before its creation at {created}",
                e.replay_from
            ));
        }
    }
    Ok(())
}

/// Bytes after the headers of the segments a replay after `from` reads (those not skipped by
/// the coverage rule of [`WalReader`]).
///
/// # Errors
///
/// `UnsupportedFormat` naming the first of them whose header is of another format, older,
/// newer or P0 (the classifier of [`WalReader`], run on every segment the replay
/// will read, before recovery writes anything, such as the pre-replay lease's manifest); I/O
/// errors.
fn replay_bytes(vfs: &dyn Vfs, from: Timestamp) -> Result<u64> {
    let segments = list_segments(vfs)?;
    let mut bytes = 0u64;
    for (i, (_, name)) in segments.iter().enumerate() {
        if segments.get(i + 1).is_some_and(|s| s.0 <= from.next()) {
            continue;
        }
        let file = vfs.open_read(name)?;
        let len = file.len()?;
        let head = file.read_at(
            0,
            usize::try_from(len).map_or(HEADER_LEN, |l| l.min(HEADER_LEN)),
        )?;
        if let Some(e) = segment_format_error(name, &head) {
            return Err(e);
        }
        bytes = bytes.saturating_add(len.saturating_sub(HEADER_LEN as u64));
    }
    Ok(bytes)
}

/// Installs the pre-replay lease extension ([`RecoveryPlan::pre_replay_lease`]) before replay,
/// so every id recovery allocates (13b spills, re-persist files) is leased by a durable
/// manifest and no other manifest is written until the re-persist. Returns whether a manifest
/// was written (it makes the chosen state durable, so [`finish`] may clean up after it).
///
/// # Errors
///
/// The install's errors.
pub fn extend_lease_before_replay(
    plan: &RecoveryPlan,
    checkpointer: &mut Checkpointer,
    spill_unit: Option<u64>,
) -> Result<bool> {
    match plan.pre_replay_lease(spill_unit) {
        Some(ids) => checkpointer.extend_lease(ids).map(|()| true),
        None => Ok(false),
    }
}

/// The result of [`replay`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Replayed {
    /// The recovered state's timestamp: the last replayed record, or the replay start if none
    /// was replayed (every component is then at it); `first_lost − 1` when truncated.
    pub visible_ts: Timestamp,
    /// The meta state at `visible_ts`: the history's catalog, `next_txn_id` and every table's
    /// `next_sequence` raised above every replayed id.
    pub meta: DurableMeta,
    /// Records replayed (meta and history applied; mutations of tables whose component already
    /// held them were skipped).
    pub replayed: usize,
    /// The last segment ended in a torn frame or header.
    pub torn_tail: bool,
    /// The loss under [`InvalidRecordPolicy::StopBefore`].
    pub truncated: Option<Truncation>,
    /// The `first_commit_ts` of the segment holding the first lost record (the quarantine
    /// starts there).
    pub lost_segment: Option<Timestamp>,
    /// `(earliest_chunk_seg_first_ts, commit_ts)` spans for replayed chunked commits so WAL
    /// cleanup retains earlier segments holding chunks until `commit_ts` is checkpointed.
    pub chunk_segment_pins: Vec<(Timestamp, Timestamp)>,
}

/// Why a record failed.
enum RecordFailure {
    /// A meta, history or row-level rule: the policy decides.
    Rule(String),
    /// A read or target error: recovery fails with it.
    Fatal(Error),
}

/// Step 3: streams the WAL after `plan.manifest.min_replay_from()` into `target`, one segment
/// in memory at a time. Records must continue densely from `min_replay_from + 1`. Per record at
/// `ts`: the meta rules against the catalog at `ts − 1`; a catalog record at or below the
/// system component's `replay_from` must equal the history's record (a commit record must not
/// stand where the history has one); a later catalog record is pushed to the history and a
/// `CreateTable` creates the target's component; a commit record is validated by the target
/// once (if any mutation's table has `replay_from < ts`) and applied with the returned
/// `prev`s, or, if no table needs it but a persisted derived component over one of its tables
/// does ([`ReplayTarget::derived_replay_from`] `< ts`), applied unvalidated with
/// `prev`s all `None`. `next_txn_id` is raised for every replayed commit, a table's
/// `next_sequence` for every table-applied mutation (docs/internals/storage-and-wal.md: above every replayed `RowId`).
/// The start is the manifest's `min_replay_from`, persisted derived entries included. After
/// the last record every component's `replay_from` (persisted derived entries included) must
/// be at or below it (or equal to the start if nothing was replayed).
///
/// # Errors
///
/// `WalCorrupted { file, offset, reason }`: storage faults ([`WalReader`]), a record failing a
/// rule under `Fail` (or under `StopBefore` when it is older than a component's replay point)
/// with `reason = "<record>: <rule>"`, or a WAL ending before a component's replay point; the
/// target's and the reader's I/O errors.
pub fn replay(
    vfs: &dyn Vfs,
    plan: &mut RecoveryPlan,
    target: &mut dyn ReplayTarget,
    policy: InvalidRecordPolicy,
) -> Result<Replayed> {
    replay_cancellable(vfs, plan, target, policy, &|| Ok(()))
}

/// Cooperative-cancel variant of [`replay`], polling `check_cancel` before every WAL entry.
pub fn replay_cancellable(
    vfs: &dyn Vfs,
    plan: &mut RecoveryPlan,
    target: &mut dyn ReplayTarget,
    policy: InvalidRecordPolicy,
    check_cancel: &dyn Fn() -> Result<()>,
) -> Result<Replayed> {
    check_cancel()?;
    let from = plan.manifest.min_replay_from();
    let checkpoint_ts = plan.manifest.checkpoint_ts;
    // The highest durable replay point: a record at or below it cannot be dropped. Persisted
    // derived points are at most `checkpoint_ts` (P3), so `StopBefore` is unchanged by them.
    let max_replay_from = plan.manifest.max_replay_from();
    let mut meta = plan.history.meta_at(from);
    meta.next_txn_id = plan.next_txn_id;
    for (t, c) in &plan.manifest.tables {
        if let Some(m) = meta.tables.get_mut(t) {
            m.next_sequence = c.next_sequence();
        }
    }
    let mut reader = WalReader::new(vfs, from)?;
    if !reader.has_segments() && plan.pending.is_empty() {
        return Err(Error::wal_corrupted(
            String::new(),
            0,
            "no WAL segments found".to_owned(),
        ));
    }
    let mut last = None::<Timestamp>;
    let mut replayed = 0usize;
    let mut stopped: Option<(Truncation, Timestamp)> = None;
    let mut chunk_segment_pins: Vec<(Timestamp, Timestamp)> = Vec::new();
    while let Some(entry) = {
        check_cancel()?;
        reader.next_entry()?
    } {
        check_cancel()?;
        let Some(segment_first_ts) = reader.current_segment_first_ts() else {
            return Err(Error::wal_corrupted(
                entry.file,
                entry.offset,
                "WAL entry returned without an active segment".to_owned(),
            ));
        };
        let ts = entry.record.commit_ts();
        let replay_res = if entry.chunks.is_empty() {
            replay_record(
                &entry.record,
                &mut meta,
                &mut plan.history,
                checkpoint_ts,
                target,
            )
        } else {
            replay_chunked_commit(vfs, &entry, &mut meta, &plan.history, checkpoint_ts, target)
        };
        match replay_res {
            Ok(()) => {
                if !entry.chunks.is_empty()
                    && let Some(first_seg_ts) = entry
                        .chunks
                        .iter()
                        .filter_map(|c| crate::wal::parse_segment_name(&c.file))
                        .min()
                {
                    chunk_segment_pins.push((first_seg_ts, ts));
                }
                replayed += 1;
                last = Some(ts);
            }
            Err(RecordFailure::Fatal(e)) => return Err(e),
            Err(RecordFailure::Rule(rule)) => {
                let describe = entry.record.describe();
                if policy == InvalidRecordPolicy::Fail || ts <= max_replay_from {
                    return Err(Error::wal_corrupted(
                        entry.file,
                        entry.offset,
                        format!("{describe}: {rule}"),
                    ));
                }
                // Stream the rest of the current segment frame-by-frame (preserving storage-fault
                // checks), then scan later segments by frame headers only.
                let mut records_lost = 1u64;
                let mut last_lost = ts;
                while let Some(rest) = {
                    check_cancel()?;
                    reader.next_entry_in_current_segment()?
                } {
                    records_lost += 1;
                    last_lost = last_lost.max(rest.record.commit_ts());
                }
                check_cancel()?;
                let (more, more_last) = reader.count_remaining_frames()?;
                records_lost += more;
                last_lost = last_lost.max(more_last.unwrap_or(last_lost));
                let truncation = Truncation {
                    first_lost: ts,
                    last_lost,
                    records_lost,
                    record: describe,
                    rule,
                };
                stopped = Some((truncation, segment_first_ts));
                break;
            }
        }
    }
    let (torn_tail, discarded_tail_bytes, lost_after_tear) = if stopped.is_some() {
        (false, 0, 0)
    } else {
        (
            reader.torn_tail(),
            reader.discarded_tail_bytes(),
            reader.lost_after_tear(),
        )
    };
    let last_file = reader.last_segment_name().map(str::to_owned);
    let end = last.unwrap_or(from);
    let components = std::iter::once(("system".to_owned(), plan.manifest.system.replay_from))
        .chain(
            plan.manifest
                .tables
                .iter()
                .map(|(t, c)| (format!("table {t}"), c.replay_from())),
        )
        .chain(
            plan.manifest
                .persisted_derived()
                .map(|(k, e)| (format!("{k:?}"), e.replay_from)),
        )
        .chain(
            plan.manifest
                .index_segments
                .iter()
                .map(|(id, e)| (format!("index segment {id}"), e.replay_from)),
        );
    for (component, replay_from) in components {
        if replay_from > end {
            crate::probe::code_probe("recovery.wal_end_before_component");
            return Err(Error::wal_corrupted(
                last_file.unwrap_or_default(),
                0,
                format!(
                    "the WAL ends at {end} before component {component}'s replay point {replay_from}"
                ),
            ));
        }
    }
    meta.visible_ts = end;
    if let Some(max_seen) = reader.max_seen_txn_id() {
        let next = TxnId::new(max_seen.get().saturating_add(1));
        meta.next_txn_id = meta.next_txn_id.max(next);
    }
    for (t, c) in &plan.manifest.tables {
        if let Some(m) = meta.tables.get_mut(t) {
            m.next_sequence = m.next_sequence.max(c.next_sequence());
        }
    }
    let (truncated, lost_segment) = match stopped {
        Some((t, segment)) => (Some(t), Some(segment)),
        None => (None, None),
    };
    plan.report.replayed = replayed;
    plan.report.torn_tail = torn_tail;
    plan.report.discarded_tail_bytes = discarded_tail_bytes;
    plan.report.lost_after_tear = lost_after_tear;
    if plan.report.truncated.is_none() {
        plan.report.truncated.clone_from(&truncated);
    }
    Ok(Replayed {
        visible_ts: end,
        meta,
        replayed,
        torn_tail,
        truncated,
        lost_segment,
        chunk_segment_pins,
    })
}

/// Replays one chunked commit (`KIND_TXN_COMMIT`, ADR-0081) by streaming each chunk from the WAL
/// on demand so recovery memory stays bounded to one 4 MiB chunk at a time.
///
/// Performs a bounded validate-only pass over every chunk before mutating `target` or `meta` so
/// `InvalidRecordPolicy::StopBefore` never leaves a chunked transaction partially applied.
fn replay_chunked_commit(
    vfs: &dyn Vfs,
    entry: &crate::wal::WalEntry,
    meta: &mut DurableMeta,
    history: &CatalogHistory,
    checkpoint_ts: Timestamp,
    target: &mut dyn ReplayTarget,
) -> std::result::Result<(), RecordFailure> {
    let Record::Commit(tail) = &entry.record else {
        return Err(RecordFailure::Rule(
            "chunked entry must carry a Commit record".to_owned(),
        ));
    };
    let ts = tail.commit_ts;
    meta.validate_chunked_header(ts, tail.txn_id, tail.catalog_version)
        .map_err(|e| RecordFailure::Rule(e.to_string()))?;
    if ts <= checkpoint_ts && history.record_at(ts).is_some() {
        return Err(RecordFailure::Rule(
            "commit record where the system component has a catalog record".to_owned(),
        ));
    }

    const REPLAY_SUB_BATCH: usize = 4096;

    // Pass 1: validate every chunk and tail sub-batch before mutating `target` or `meta` so
    // `InvalidRecordPolicy::StopBefore` remains strictly atomic across chunked commits.
    // `pk_state` spans all sub-batches so a delete in an earlier slice frees its PK for a later
    // insert and duplicate PKs across slices are rejected.
    let mut prev_last = None;
    let mut pass1_pk = ChunkPkState::default();
    let mut validate_slice =
        |mutations: Vec<crate::record::RowMutation>| -> std::result::Result<(), RecordFailure> {
            if mutations.is_empty() {
                return Ok(());
            }
            meta.validate_chunk_mutations(ts, &mutations, &mut prev_last)
                .map_err(|e| RecordFailure::Rule(e.to_string()))?;
            let any_table = mutations
                .iter()
                .any(|m| target.replay_from(m.table).is_some_and(|r| r < ts));
            if any_table {
                let chunk_rec = CommitRecord {
                    commit_ts: ts,
                    txn_id: tail.txn_id,
                    catalog_version: tail.catalog_version,
                    mutations,
                };
                let _rows = target
                    .validate_chunk(ts, &chunk_rec, &mut pass1_pk)
                    .map_err(RecordFailure::Fatal)?
                    .map_err(|e| RecordFailure::Rule(e.to_string()))?;
            }
            Ok(())
        };
    for loc in &entry.chunks {
        let chunk = crate::wal::read_chunk(vfs, loc).map_err(RecordFailure::Fatal)?;
        if chunk.txn_id != tail.txn_id {
            return Err(RecordFailure::Rule(format!(
                "chunk txn_id {} differs from commit txn_id {}",
                chunk.txn_id, tail.txn_id
            )));
        }
        let mut iter = chunk.mutations.into_iter();
        loop {
            let batch: Vec<crate::record::RowMutation> =
                iter.by_ref().take(REPLAY_SUB_BATCH).collect();
            if batch.is_empty() {
                break;
            }
            validate_slice(batch)?;
        }
    }
    if !tail.mutations.is_empty() {
        validate_slice(tail.mutations.clone())?;
    }
    drop(pass1_pk);

    // Pass 2: all chunks validated cleanly; drain pre-commit memtables and apply atomically.
    target
        .begin_chunked_commit(ts)
        .map_err(RecordFailure::Fatal)?;
    let mut pass2_pk = ChunkPkState::default();
    let mut apply_slice = |mutations: Vec<crate::record::RowMutation>,
                           meta: &mut DurableMeta,
                           target: &mut dyn ReplayTarget|
     -> std::result::Result<(), RecordFailure> {
        if mutations.is_empty() {
            return Ok(());
        }
        let any_table = mutations
            .iter()
            .any(|m| target.replay_from(m.table).is_some_and(|r| r < ts));
        let any_derived = !any_table
            && mutations
                .iter()
                .any(|m| target.derived_replay_from(m.table).is_some_and(|r| r < ts));
        if any_table {
            let chunk_rec = CommitRecord {
                commit_ts: ts,
                txn_id: tail.txn_id,
                catalog_version: tail.catalog_version,
                mutations,
            };
            let rows = target
                .validate_chunk(ts, &chunk_rec, &mut pass2_pk)
                .map_err(RecordFailure::Fatal)?
                .map_err(|e| RecordFailure::Rule(e.to_string()))?;
            target
                .apply(&chunk_rec, &rows)
                .map_err(RecordFailure::Fatal)?;
            meta.apply_chunk_mutations(&chunk_rec.mutations);
        } else if any_derived {
            let chunk_rec = CommitRecord {
                commit_ts: ts,
                txn_id: tail.txn_id,
                catalog_version: tail.catalog_version,
                mutations,
            };
            target
                .apply(&chunk_rec, &ResolvedRows::none(chunk_rec.mutations.len()))
                .map_err(RecordFailure::Fatal)?;
            meta.apply_chunk_mutations(&chunk_rec.mutations);
        } else {
            meta.apply_chunk_mutations(&mutations);
        }
        Ok(())
    };

    for loc in &entry.chunks {
        let chunk = crate::wal::read_chunk(vfs, loc).map_err(RecordFailure::Fatal)?;
        let mut iter = chunk.mutations.into_iter();
        loop {
            let batch: Vec<crate::record::RowMutation> =
                iter.by_ref().take(REPLAY_SUB_BATCH).collect();
            if batch.is_empty() {
                break;
            }
            apply_slice(batch, meta, target)?;
        }
    }
    if !tail.mutations.is_empty() {
        apply_slice(tail.mutations.clone(), meta, target)?;
    }
    target
        .finish_chunked_commit(ts)
        .map_err(RecordFailure::Fatal)?;
    meta.finish_chunked_commit(ts, tail.txn_id, &[]);
    Ok(())
}

/// One record of [`replay`]: every check before any change, then the history, the target and
/// the meta state.
fn replay_record(
    record: &Record,
    meta: &mut DurableMeta,
    history: &mut CatalogHistory,
    checkpoint_ts: Timestamp,
    target: &mut dyn ReplayTarget,
) -> std::result::Result<(), RecordFailure> {
    let ts = record.commit_ts();
    meta.validate(record)
        .map_err(|e| RecordFailure::Rule(e.to_string()))?;
    match record {
        Record::Catalog(c) if ts <= checkpoint_ts => {
            if history.record_at(ts) != Some(c) {
                return Err(RecordFailure::Rule(
                    "catalog record differs from the system component".to_owned(),
                ));
            }
        }
        Record::Catalog(c) => {
            history
                .push(c)
                .map_err(|e| RecordFailure::Rule(e.to_string()))?;
            for op in c.change.ops() {
                match op {
                    CatalogChange::CreateTable(def) => {
                        target.create_table(def, ts).map_err(RecordFailure::Fatal)?;
                    }
                    CatalogChange::CreateTableWithIndexes { table, indexes } => {
                        target
                            .create_table(table, ts)
                            .map_err(RecordFailure::Fatal)?;
                        for idx in indexes {
                            target.create_index(idx, ts).map_err(RecordFailure::Fatal)?;
                        }
                    }
                    CatalogChange::AlterTable { table, .. } => {
                        let Some((def, _)) = history.table_at(*table, ts) else {
                            return Err(RecordFailure::Rule(format!(
                                "altered table {table} missing from catalog history at {ts}"
                            )));
                        };
                        let def = def.clone();
                        target.alter_table(&def, ts).map_err(RecordFailure::Fatal)?;
                    }
                    CatalogChange::CreateIndex(def) => {
                        target.create_index(def, ts).map_err(RecordFailure::Fatal)?;
                    }
                    CatalogChange::DropIndex { index }
                    | CatalogChange::IndexFailed { index, .. } => {
                        target.drop_index(*index, ts);
                    }
                    CatalogChange::DropTable { table } => target.drop_table(*table, ts),
                    _ => {}
                }
            }
        }
        Record::Commit(c) => {
            if ts <= checkpoint_ts && history.record_at(ts).is_some() {
                return Err(RecordFailure::Rule(
                    "commit record where the system component has a catalog record".to_owned(),
                ));
            }
            let applied: Vec<bool> = c
                .mutations
                .iter()
                .map(|m| target.replay_from(m.table).is_some_and(|r| r < ts))
                .collect();
            if applied.contains(&true) {
                let rows = target
                    .validate(ts, c)
                    .map_err(RecordFailure::Fatal)?
                    .map_err(|e| RecordFailure::Rule(e.to_string()))?;
                target.apply(c, &rows).map_err(RecordFailure::Fatal)?;
            } else if c
                .mutations
                .iter()
                .any(|m| target.derived_replay_from(m.table).is_some_and(|r| r < ts))
            {
                // Replay routing: only derived components need the record. Every
                // table holds it already, so it was validated when they applied it (at commit
                // or in an earlier recovery); nothing is validated and `prevs` are all `None`.
                target
                    .apply(c, &ResolvedRows::none(c.mutations.len()))
                    .map_err(RecordFailure::Fatal)?;
            }
            // `next_txn_id` for every replayed commit, `next_sequence` for every applied
            // mutation (a skipped one is covered by its component's `next_sequence`).
            meta.next_txn_id = meta.next_txn_id.max(TxnId::new(c.txn_id.get() + 1));
            for (m, _) in c.mutations.iter().zip(&applied).filter(|(_, a)| **a) {
                if let Some(t) = meta.tables.get_mut(&m.table) {
                    t.next_sequence = t.next_sequence.max(m.row_id.sequence + 1);
                }
            }
            meta.visible_ts = ts;
            return Ok(());
        }
    }
    meta.apply(record);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Loss reports and quarantine
// ---------------------------------------------------------------------------------------------

const REPORT_MAGIC: [u8; 8] = *b"RZLOST\0\x01";

/// `lost-<first_lost:020>-<k>.<ext>` for a report (`ext` = `report` or `done`).
pub fn report_name(first_lost: Timestamp, k: u64, ext: &str) -> String {
    format!("lost-{:020}-{k}.{ext}", first_lost.get())
}

/// `lost-<first_lost:020>-<segment_ts:020>-<k>.wal`: a quarantined segment (a name
/// `list_segments` never matches).
pub fn lost_segment_name(first_lost: Timestamp, segment_ts: Timestamp, k: u64) -> String {
    format!(
        "lost-{:020}-{:020}-{k}.wal",
        first_lost.get(),
        segment_ts.get()
    )
}

fn digits20(s: &str) -> Option<u64> {
    (s.len() == 20 && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse().ok())
        .flatten()
}

/// `(first_lost, k, ext)` of a report name.
fn parse_report_name(name: &str) -> Option<(Timestamp, u64, &str)> {
    let rest = name.strip_prefix("lost-")?;
    let (stem, ext) = rest.rsplit_once('.')?;
    if ext != "report" && ext != "done" {
        return None;
    }
    let (first, k) = stem.split_once('-')?;
    let k = (!k.is_empty() && k.bytes().all(|b| b.is_ascii_digit()))
        .then(|| k.parse().ok())
        .flatten()?;
    Some((Timestamp::new(digits20(first)?), k, ext))
}

fn encode_report(t: &Truncation) -> Vec<u8> {
    let mut w = Writer::new();
    for b in REPORT_MAGIC {
        w.u8(b);
    }
    w.u64(t.first_lost.get());
    w.u64(t.last_lost.get());
    w.u64(t.records_lost);
    w.str(&t.record);
    w.str(&t.rule);
    let mut bytes = w.into_bytes();
    let crc = crate::crc32c(&bytes);
    bytes.extend_from_slice(&crc.to_le_bytes());
    bytes
}

fn decode_report(data: &[u8]) -> std::result::Result<Truncation, crate::CodecError> {
    use crate::CodecError as E;
    let (body, crc) = data
        .split_last_chunk::<4>()
        .ok_or(E::Corrupt("too short"))?;
    if crate::crc32c(body) != u32::from_le_bytes(*crc) {
        return Err(E::CrcMismatch {
            what: "CRC mismatch",
        });
    }
    let mut r = Reader::new(body);
    if r.bytes(8)? != REPORT_MAGIC {
        return Err(E::BadMagic { what: "magic" });
    }
    let t = Truncation {
        first_lost: Timestamp::new(r.u64()?),
        last_lost: Timestamp::new(r.u64()?),
        records_lost: r.u64()?,
        record: r.str()?,
        rule: r.str()?,
    };
    r.finish()?;
    Ok(t)
}

type Reports = (Vec<PendingReport>, Vec<String>, Vec<String>);

/// Pending reports (decoded), torn pending reports, and the listed loss files (`.done`
/// reports and quarantined segments).
fn read_reports(vfs: &dyn Vfs, names: &[String]) -> Result<Reports> {
    let (mut pending, mut torn, mut listed) = (Vec::new(), Vec::new(), Vec::new());
    for name in names.iter().filter(|n| n.starts_with("lost-")) {
        match parse_report_name(name) {
            Some((first_lost, k, "report")) => {
                const MAX_REPORT_LEN: u64 = 16 * 1024 * 1024;
                let rf = vfs.open_read(name)?;
                if rf.len()? > MAX_REPORT_LEN {
                    torn.push(name.clone());
                    continue;
                }
                match decode_report(&rf.read_all()?) {
                    Ok(truncation) if truncation.first_lost == first_lost => {
                        pending.push(PendingReport {
                            name: name.clone(),
                            k,
                            truncation,
                        });
                    }
                    _ => torn.push(name.clone()),
                }
            }
            Some(_) => listed.push(name.clone()),
            None if name.ends_with(".wal") => listed.push(name.clone()),
            None => {}
        }
    }
    Ok((pending, torn, listed))
}

/// The smallest `k` for which `name(k)` is not in `names`.
fn unused_k(names: &BTreeSet<String>, name: impl Fn(u64) -> Vec<String>) -> u64 {
    (0..)
        .find(|&k| name(k).iter().all(|n| !names.contains(n)))
        .unwrap_or(0)
}

/// Step 6: after the caller re-persisted (`wrote_manifest`: this recovery installed a manifest,
/// the pre-replay lease extension included):
///
/// 1. truncated: the side file `lost-<first_lost>-<k>.report` (create, append, `sync`,
///    `sync_dir`), unless a pending report for this `first_lost` exists (kept and completed);
///    then every segment from the one holding the first lost record on is renamed, **newest
///    first**, each rename followed by its own `sync_dir`, to
///    `lost-<first_lost>-<segment_ts>-<k>.wal`, so the remaining `wal-*` segments stay a
///    contiguous prefix after a crash at any point;
/// 2. every pending report (this one, and those of earlier recoveries) is renamed to `.done`
///    and the directory synced (the loss is acknowledged); torn pending reports are removed;
/// 3. `wal-<visible_ts + 1>.log` is removed if it exists and the fresh segment created;
/// 4. only if `wrote_manifest` and no manifest numbered above the chosen one exists:
///    [`Checkpointer::cleanup`] and the orphan scan ([`Checkpointer::remove_orphans`]),
///    reported to the checkpointer's probe as `RecoveryCleanup`; otherwise the orphans are
///    reported as kept.
///
/// A truncated recovery must leave the checkpointer's current manifest durable with every
/// component at `visible_ts` (`min_replay_from ≥ visible_ts`): only then is no record of the
/// quarantined segments still needed. So must a recovery of a torn
/// tail, checked before the fresh segment is created.
///
/// # Errors
///
/// `Unsupported` for a truncated recovery or one of a torn tail whose current manifest is not
/// durable at the recovered state; I/O errors of the side
/// file, the renames and the fresh segment (cleanup errors are ignored: cleanup repeats later).
pub fn finish(
    vfs: &Arc<dyn Vfs>,
    plan: RecoveryPlan,
    replayed: &Replayed,
    checkpointer: &mut Checkpointer,
    segment_size: u64,
    preallocate: bool,
    wrote_manifest: bool,
) -> Result<(WalWriter, RecoveryReport)> {
    let fs = vfs.as_ref();
    let RecoveryPlan {
        mut report,
        pending,
        torn_reports,
        newer_manifest_exists,
        names,
        ..
    } = plan;
    if !torn_reports.is_empty() {
        for name in &torn_reports {
            fs.remove(name)?;
        }
        fs.sync_dir()?;
    }
    let mut to_acknowledge: Vec<(String, Timestamp, u64)> = pending
        .iter()
        .map(|p| (p.name.clone(), p.truncation.first_lost, p.k))
        .collect();
    // Every component at `visible_ts` in a manifest this process made durable: the WAL up to
    // `visible_ts` is no longer needed (code review of item 4: a lease extension re-installs
    // the chosen manifest, whose lagging components still need their segments).
    let covered = checkpointer.is_durable()
        && checkpointer.current().min_replay_from() >= replayed.visible_ts;
    // After a torn tail the fresh segment follows the torn one, which a
    // replay from an older manifest would then refuse as corrupted (no longer the last); a
    // loaded manifest is not known durable, so the recovered state must be in one this process
    // made durable first.
    if report.torn_tail && !covered {
        return Err(Error::Unsupported {
            message: "a recovery of a torn tail must install a manifest at the recovered state \
                      before the next segment"
                .to_owned(),
        });
    }
    if let Some(t) = &replayed.truncated {
        if !covered {
            // The quarantine drops records below `first_lost` too (they share its segment):
            // the state at `first_lost - 1` must be durable first (re-persist is mandatory).
            return Err(Error::Unsupported {
                message: "a truncated recovery must install a manifest at the recovered state \
                          before the quarantine"
                    .to_owned(),
            });
        }
        let first = t.first_lost;
        if !pending.iter().any(|p| p.truncation.first_lost == first) {
            let names: BTreeSet<String> = fs.list()?.into_iter().collect();
            let k = unused_k(&names, |k| {
                vec![
                    report_name(first, k, "report"),
                    report_name(first, k, "done"),
                ]
            });
            let name = report_name(first, k, "report");
            let mut file = fs.create(&name)?;
            file.append(&encode_report(t))?;
            file.sync()?;
            fs.sync_dir()?;
            to_acknowledge.push((name, first, k));
        }
        quarantine(fs, first, replayed.lost_segment.unwrap_or(first))?;
    }
    if replayed.visible_ts.get() == u64::MAX {
        return Err(Error::wal_corrupted(
            "wal".to_owned(),
            0,
            "recovered visible_ts at u64::MAX cannot open next WAL segment".to_owned(),
        ));
    }
    let wal = match WalWriter::create_with(
        vfs.clone(),
        replayed.visible_ts.next(),
        segment_size,
        preallocate,
    ) {
        Ok(wal) => wal,
        Err(Error::Io(_)) if preallocate && wrote_manifest && !newer_manifest_exists => {
            // Tight-disk recovery (e.g. after ENOSPC): reclaim superseded manifests, retired
            // files, and earlier covered WAL segments (keeping the newest segment for
            // `previous_salt`), then open the initial segment un-preallocated if needed so the
            // post-open cleanup below can delete the remaining covered WAL segment too.
            if let Ok(segs) = list_segments(fs) {
                let seg_list = SegmentList::new(segs);
                for &(first_seg_ts, commit_ts) in &replayed.chunk_segment_pins {
                    seg_list.pin_chunk_span(first_seg_ts, commit_ts);
                }
                checkpointer.set_segments(seg_list);
                checkpointer.cleanup();
            }
            match WalWriter::create_with(
                vfs.clone(),
                replayed.visible_ts.next(),
                segment_size,
                true,
            ) {
                Ok(wal) => wal,
                Err(Error::Io(_)) => WalWriter::create_with_initial_preallocate(
                    vfs.clone(),
                    replayed.visible_ts.next(),
                    segment_size,
                    false,
                    true,
                )?,
                Err(e) => return Err(e),
            }
        }
        Err(e) => return Err(e),
    };
    for (name, first, k) in to_acknowledge {
        let done = report_name(first, k, "done");
        fs.rename(&name, &done)?;
        fs.sync_dir()?;
    }
    // Cleanup deletes covered segments from the writer's list, never listing.
    let seg_list = wal.segment_list();
    for &(first_seg_ts, commit_ts) in &replayed.chunk_segment_pins {
        seg_list.pin_chunk_span(first_seg_ts, commit_ts);
    }
    checkpointer.set_segments(seg_list);

    if wrote_manifest && !newer_manifest_exists {
        // Reported as the recovery's cleanup, not as a checkpoint's.
        #[cfg(feature = "testing")]
        let probe = checkpointer.take_probe();
        #[cfg(feature = "testing")]
        mark(probe.as_ref(), Phase::RecoveryCleanup);
        checkpointer.cleanup();
        // P0 checkpoints and `.tmp` files of recovery's listing (no runtime cleanup lists).
        let _ = checkpointer.remove_leftovers(&names);
        report.orphans_deleted = checkpointer.remove_orphans().unwrap_or_default();
        #[cfg(feature = "testing")]
        checkpointer.set_probe(probe);
    } else {
        // Private spill temp files are never manifest-referenced, so sweep them even on quiet reopen.
        let _ = checkpointer.remove_spill_leftovers(&names);
        report.orphans_kept = checkpointer.orphans().unwrap_or_default();
        // A quiet reopen freezes them; the first successful
        // install of this process deletes them, each re-checked (not after a newer manifest
        // was seen: docs/internals/storage-and-wal.md).
        if !wrote_manifest && !newer_manifest_exists && !report.orphans_kept.is_empty() {
            checkpointer.defer_orphans(report.orphans_kept.iter().cloned().collect());
        }
    }
    report.lost_files = fs
        .list()?
        .into_iter()
        .filter(|n| n.starts_with("lost-") && !n.ends_with(".report"))
        .collect();
    Ok((wal, report))
}

/// Renames every `wal-*` segment with `first_commit_ts ≥ from_segment` to a `lost-*.wal` name,
/// newest first, each rename followed by a `sync_dir`.
fn quarantine(vfs: &dyn Vfs, first_lost: Timestamp, from_segment: Timestamp) -> Result<()> {
    let mut segments: Vec<(Timestamp, String)> = list_segments(vfs)?
        .into_iter()
        .filter(|(ts, _)| *ts >= from_segment)
        .collect();
    segments.reverse();
    let mut names: BTreeSet<String> = vfs.list()?.into_iter().collect();
    for (ts, name) in segments {
        debug_assert_eq!(parse_segment_name(&name), Some(ts));
        let k = unused_k(&names, |k| vec![lost_segment_name(first_lost, ts, k)]);
        let to = lost_segment_name(first_lost, ts, k);
        vfs.rename(&name, &to)?;
        vfs.sync_dir()?;
        names.remove(&name);
        names.insert(to);
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// The full-state target
// ---------------------------------------------------------------------------------------------

/// A [`DurableState`] as a [`ReplayTarget`] (the test support's `MirroredDurable`):
/// every table's rows in memory, each table with its component's replay point. Validation is
/// [`DurableState::validate`]'s row-level part restricted to the tables whose `replay_from` is
/// below the record (the state of those tables is exactly at `ts − 1` then).
#[cfg(feature = "testing")]
#[derive(Debug)]
pub struct FullStateTarget {
    state: DurableState,
    replay_from: BTreeMap<TableId, Timestamp>,
}

#[cfg(feature = "testing")]
impl FullStateTarget {
    /// Loads the components of `plan`: streams every full-state table file
    /// ([`TableFileReader`], file and row checks, primary key uniqueness here).
    ///
    /// # Errors
    ///
    /// `CheckpointCorrupted` naming the file and the check; `Unsupported` for an LSM entry
    /// (13b); I/O errors.
    pub fn open(plan: &mut RecoveryPlan, vfs: &dyn Vfs) -> Result<Self> {
        Self::open_with(plan, vfs, false)
    }

    /// [`FullStateTarget::open`]; with `skip_lsm` an LSM entry's table is loaded without rows
    /// (its catalog entry and counters only) instead of failing (test support: the caller
    /// reads the LSM runs itself, `rizzdb_txn::testing`).
    pub(crate) fn open_with(
        plan: &mut RecoveryPlan,
        vfs: &dyn Vfs,
        skip_lsm: bool,
    ) -> Result<Self> {
        let replay_from = plan
            .manifest
            .tables
            .iter()
            .map(|(t, c)| (*t, c.replay_from()))
            .collect();
        let meta = plan.meta_at_checkpoint();
        let mut state = DurableState {
            visible_ts: meta.visible_ts,
            catalog_version: meta.catalog_version,
            next_txn_id: meta.next_txn_id,
            indexes: meta.indexes.clone(),
            lifecycle: meta.lifecycle.clone(),
            ..DurableState::default()
        };
        for (t, m) in &meta.tables {
            let mut table = TableState::new(m.def.clone(), m.created_at);
            table.next_sequence = m.next_sequence;
            match plan.manifest.tables.get(t) {
                Some(TableComponent::FullState(entry)) => {
                    let mut reader =
                        TableFileReader::open(vfs, &plan.names, entry, &m.def, m.created_at)?;
                    while let Some((id, ts, row)) = reader.next_row()? {
                        if !table.load_row(id, ts, row) {
                            return Err(corrupted(
                                reader.name(),
                                format!("duplicate primary key at {id:?}"),
                            ));
                        }
                    }
                }
                Some(TableComponent::Lsm(_)) if skip_lsm => {}
                Some(TableComponent::Lsm(_)) => {
                    return Err(Error::Unsupported {
                        message: format!("table {t}: an LSM component"),
                    });
                }
                None => {}
            }
            state.tables.insert(*t, table);
        }
        Ok(Self { state, replay_from })
    }

    /// The recovered state after [`replay`]: the rows, with the catalog and counters of
    /// `replayed.meta`.
    pub fn into_state(self, replayed: &Replayed) -> DurableState {
        let mut state = self.state;
        let meta = &replayed.meta;
        state.visible_ts = meta.visible_ts;
        state.catalog_version = meta.catalog_version;
        state.next_txn_id = meta.next_txn_id;
        state.indexes.clone_from(&meta.indexes);
        state.lifecycle.clone_from(&meta.lifecycle);
        for (t, m) in &meta.tables {
            if let Some(table) = state.tables.get_mut(t) {
                table.next_sequence = m.next_sequence;
            }
        }
        state
    }

    /// The state as loaded by [`FullStateTarget::open`], before any replay: the catalog and
    /// counters at `checkpoint_ts`, every table's rows at its component's replay point.
    pub fn into_loaded(self) -> DurableState {
        self.state
    }

    fn applies(&self, ts: Timestamp) -> impl Fn(TableId) -> bool + '_ {
        move |t| self.replay_from.get(&t).is_some_and(|r| *r < ts)
    }
}

#[cfg(feature = "testing")]
impl ReplayTarget for FullStateTarget {
    fn replay_from(&self, table: TableId) -> Option<Timestamp> {
        self.replay_from.get(&table).copied()
    }

    fn create_table(&mut self, def: &TableDef, ts: Timestamp) -> Result<()> {
        self.state
            .tables
            .insert(def.id, TableState::new(def.clone(), ts));
        self.replay_from.insert(def.id, ts);
        Ok(())
    }

    fn alter_table(&mut self, def: &TableDef, ts: Timestamp) -> Result<()> {
        let t = self.state.tables.get_mut(&def.id).ok_or_else(|| {
            Error::checkpoint_corrupted(
                "replay".to_owned(),
                format!("replayed AlterTable at {ts} for unknown table {}", def.id),
            )
        })?;
        t.def = def.clone();
        Ok(())
    }

    fn validate(
        &mut self,
        ts: Timestamp,
        record: &CommitRecord,
    ) -> Result<std::result::Result<ResolvedRows, crate::ReplayValidationError>> {
        Ok(self.state.validate_rows(record, self.applies(ts)))
    }

    fn validate_chunk(
        &mut self,
        ts: Timestamp,
        record: &CommitRecord,
        pk_state: &mut ChunkPkState,
    ) -> Result<std::result::Result<ResolvedRows, crate::ReplayValidationError>> {
        let Ok(res) = validate_chunked_rows(record, self.applies(ts), &self.state, pk_state);
        Ok(res)
    }

    fn apply(&mut self, record: &CommitRecord, _rows: &ResolvedRows) -> Result<()> {
        let ts = record.commit_ts;
        let replay_from = &self.replay_from;
        self.state
            .apply_rows(record, |t| replay_from.get(&t).is_some_and(|r| *r < ts));
        Ok(())
    }
}
