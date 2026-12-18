//! Out-of-row blob file staging, engine catalog, and MVCC garbage collection (`ADR-0089`).

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use rizzdb_core::{
    BlobKind, BlobReader, BlobRef, ColumnId, Error, MAX_VALUE_BYTES, Result, Row, TableDef,
    TableId, Timestamp, Value,
};
use rizzdb_log::blob::BlobFileWriter;
use rizzdb_log::files::{FileId, FileKind, file_name};
use rizzdb_log::manifest::BlobEntry;
use rizzdb_log::{Checkpointer, Vfs};

use crate::authority::lock_manifest;

/// Target `.blb` file size before a transaction or bulk load rolls over to a fresh `.blb` file.
pub(crate) const BLOB_FILE_TARGET_BYTES: u64 = 64 << 20;

/// Checks that every inline `Text`/`Json`/`Bytes` value in `row` is within `MAX_VALUE_BYTES`.
pub(crate) fn check_row_value_sizes(row: &Row) -> Result<()> {
    for v in row.values() {
        check_value_size(v)?;
    }
    Ok(())
}

/// Checks that a single `Value` is within `MAX_VALUE_BYTES` (`1 GiB`).
#[inline]
pub(crate) fn check_value_size(v: &Value) -> Result<()> {
    let len = match v {
        Value::Text(s) => s.len(),
        Value::Json(j) => j.as_str().len(),
        Value::Bytes(b) => b.len(),
        _ => return Ok(()),
    };
    if len > MAX_VALUE_BYTES {
        return Err(Error::TransactionTooLarge { size: len });
    }
    Ok(())
}

/// Returns `(BlobKind, payload_bytes)` if `v` is a variable-length value strictly larger than
/// `threshold`.
#[inline]
pub(crate) fn blob_payload(v: &Value, threshold: usize) -> Option<(BlobKind, &[u8])> {
    match v {
        Value::Text(s) if s.len() > threshold => Some((BlobKind::Text, s.as_bytes())),
        Value::Json(j) if j.as_str().len() > threshold => {
            Some((BlobKind::Json, j.as_str().as_bytes()))
        }
        Value::Bytes(b) if b.len() > threshold => Some((BlobKind::Bytes, b.as_ref())),
        _ => None,
    }
}

/// Resolves slot `c` of `row` under `def`, reading `.blb` only if `row` holds an out-of-row
/// reference at `c`.
#[inline]
pub(crate) fn resolve_slot_cow<'a>(
    row: &'a Row,
    def: &'a TableDef,
    c: ColumnId,
    reader: &dyn BlobReader,
) -> Result<std::borrow::Cow<'a, Value>> {
    if row.has_blobs()
        && !def.is_dropped(c)
        && let Some((kind, bref)) = row.blob_at(c.index())
    {
        return Ok(std::borrow::Cow::Owned(reader.read_blob(kind, bref)?));
    }
    Ok(std::borrow::Cow::Borrowed(row.slot(def, c)))
}

/// Resolves all out-of-row blobs in `row` if present, avoiding cloning when `row` is inline.
#[inline]
pub(crate) fn resolve_row_owned(row: Row, reader: &dyn BlobReader) -> Result<Row> {
    if !row.has_blobs() {
        return Ok(row);
    }
    let resolved = row.resolve_all(reader)?;
    debug_assert!(!resolved.has_blobs());
    Ok(resolved)
}

/// Resolves only the given `slots` of `row` into a new `Row` (preserving other blobs intact).
/// Returns `Cow::Borrowed(row)` when none of `slots` holds a `BlobRef`.
pub(crate) fn resolve_row_slots<'a>(
    row: &'a Row,
    slots: &[ColumnId],
    reader: &dyn BlobReader,
) -> Result<std::borrow::Cow<'a, Row>> {
    if !row.has_blobs() || !slots.iter().any(|c| row.blob_at(c.index()).is_some()) {
        return Ok(std::borrow::Cow::Borrowed(row));
    }
    let mut values = row.values().to_vec();
    let mut remaining_blobs = Vec::new();
    for &(slot, kind, bref) in row.blobs() {
        let s = usize::from(slot);
        if slots.iter().any(|c| c.index() == s) {
            if s < values.len() {
                values[s] = reader.read_blob(kind, bref)?;
            }
        } else {
            remaining_blobs.push((slot, kind, bref));
        }
    }
    Ok(std::borrow::Cow::Owned(Row::with_blobs(
        values,
        remaining_blobs,
    )))
}

/// Resolves `cols_for_table(t)` on any `WriteOp` in `writes` carrying blobs on those slots.
/// Returns `Ok(None)` without cloning when no write has blobs on the indexed columns.
pub(crate) fn resolve_write_ops_for_cols(
    writes: &BTreeMap<(TableId, rizzdb_core::RowId), crate::txn::WriteOp>,
    cols_for_table: impl Fn(TableId) -> Vec<ColumnId>,
    reader: &dyn BlobReader,
) -> Result<Option<BTreeMap<(TableId, rizzdb_core::RowId), crate::txn::WriteOp>>> {
    let mut table_cols: BTreeMap<TableId, Vec<ColumnId>> = BTreeMap::new();
    let mut any = false;
    for (&(t, _), op) in writes {
        let row = match op {
            crate::txn::WriteOp::Insert(r)
            | crate::txn::WriteOp::Update(r, _)
            | crate::txn::WriteOp::Patch(r, ..) => r,
            crate::txn::WriteOp::Delete(..) | crate::txn::WriteOp::Cancelled => continue,
        };
        if !row.has_blobs() {
            continue;
        }
        let cols = table_cols.entry(t).or_insert_with(|| cols_for_table(t));
        if cols.iter().any(|c| row.blob_at(c.index()).is_some()) {
            any = true;
            break;
        }
    }
    if !any {
        return Ok(None);
    }
    let mut out = BTreeMap::new();
    for (&(t, id), op) in writes {
        let cols = table_cols.entry(t).or_insert_with(|| cols_for_table(t));
        let resolved_op = match op {
            crate::txn::WriteOp::Insert(r) => {
                crate::txn::WriteOp::Insert(resolve_row_slots(r, cols, reader)?.into_owned())
            }
            crate::txn::WriteOp::Update(r, len) => {
                crate::txn::WriteOp::Update(resolve_row_slots(r, cols, reader)?.into_owned(), *len)
            }
            crate::txn::WriteOp::Patch(r, changed, len, base) => crate::txn::WriteOp::Patch(
                resolve_row_slots(r, cols, reader)?.into_owned(),
                changed.clone(),
                *len,
                *base,
            ),
            other => other.clone(),
        };
        out.insert((t, id), resolved_op);
    }
    Ok(Some(out))
}

/// Transaction-private staging area for uncommitted `.blb` files (`ADR-0089`).
///
/// Writers are created lazily per table only when a value exceeds `inline_value_threshold`.
/// Dropping `StagedBlobs` before handoff to the commit sequence best-effort deletes all
/// uncommitted `.blb` files.
pub(crate) struct StagedBlobs {
    vfs: Arc<dyn Vfs>,
    active: BTreeMap<TableId, BlobFileWriter>,
    finished: Vec<BlobEntry>,
    all_files: Vec<FileId>,
    payload_bytes: u64,
    handed_off: bool,
}

impl std::fmt::Debug for StagedBlobs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StagedBlobs")
            .field("active_tables", &self.active.len())
            .field("finished", &self.finished.len())
            .field("all_files", &self.all_files.len())
            .field("payload_bytes", &self.payload_bytes)
            .field("handed_off", &self.handed_off)
            .finish()
    }
}

/// Savepoint bookmark for [`StagedBlobs`] (`ADR-0089`).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct StagedBlobsMark {
    payload_bytes: u64,
    all_files_len: usize,
}

impl StagedBlobs {
    pub(crate) fn new(vfs: Arc<dyn Vfs>) -> Self {
        Self {
            vfs,
            active: BTreeMap::new(),
            finished: Vec::new(),
            all_files: Vec::new(),
            payload_bytes: 0,
            handed_off: false,
        }
    }

    pub(crate) fn payload_bytes(&self) -> u64 {
        self.payload_bytes
    }

    /// Captures the current staging state so savepoint rollback or a rejected write can restore
    /// `payload_bytes` and delete any `.blb` files opened strictly after the mark.
    pub(crate) fn mark(&self) -> StagedBlobsMark {
        StagedBlobsMark {
            payload_bytes: self.payload_bytes,
            all_files_len: self.all_files.len(),
        }
    }

    /// Restores `payload_bytes` to `mark` and removes any `.blb` files created strictly after
    /// `mark` (pre-mark `.blb` files remain intact so earlier writes keep valid `BlobRef`s).
    pub(crate) fn rollback_to(&mut self, mark: StagedBlobsMark) {
        self.payload_bytes = mark.payload_bytes;
        if self.all_files.len() <= mark.all_files_len {
            return;
        }
        let dropped: Vec<FileId> = self.all_files.split_off(mark.all_files_len);
        let dropped_set: HashSet<FileId> = dropped.iter().copied().collect();
        self.active.retain(|_, w| !dropped_set.contains(&w.id()));
        self.finished.retain(|e| !dropped_set.contains(&e.file.id));
        for fid in dropped {
            let _ = self.vfs.remove(&file_name(fid, FileKind::Blob));
        }
    }

    /// Externalizes any non-PK `Text`/`Json`/`Bytes` value in `row` larger than `threshold`
    /// into a staged `.blb` file for `def.id`. Preserves any existing `BlobRef`s already on `row`.
    ///
    /// Returns `(externalized_row, newly_externalized_slots)`.
    pub(crate) fn externalize_row(
        &mut self,
        def: &TableDef,
        row: Row,
        threshold: usize,
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
    ) -> Result<(Row, Vec<u16>)> {
        check_row_value_sizes(&row)?;
        let mut any = false;
        for (i, v) in row.values().iter().enumerate() {
            let cid = ColumnId::new(u16::try_from(i).expect("columns fit u16"));
            if !def.is_key_column(cid)
                && !def.is_dropped(cid)
                && blob_payload(v, threshold).is_some()
            {
                any = true;
                break;
            }
        }
        if !any {
            return Ok((row, Vec::new()));
        }

        let mut blobs: Vec<(u16, BlobKind, BlobRef)> = row.blobs().to_vec();
        let mut values = row.values().to_vec();
        let mut newly_externalized = Vec::new();
        for (i, val) in values.iter_mut().enumerate() {
            let slot = u16::try_from(i).expect("columns fit u16");
            let cid = ColumnId::new(slot);
            if def.is_key_column(cid) || def.is_dropped(cid) {
                continue;
            }
            let Some((kind, bytes)) = blob_payload(val, threshold) else {
                continue;
            };
            let bref = self.append_blob(def.id, kind, bytes, manifest)?;
            *val = Value::Null;
            blobs.retain(|(s, _, _)| *s != slot);
            blobs.push((slot, kind, bref));
            newly_externalized.push(slot);
        }
        Ok((Row::with_blobs(values, blobs), newly_externalized))
    }

    fn append_blob(
        &mut self,
        table: TableId,
        kind: BlobKind,
        bytes: &[u8],
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
    ) -> Result<BlobRef> {
        let needs_roll = self
            .active
            .get(&table)
            .is_some_and(|w| w.bytes_written() >= BLOB_FILE_TARGET_BYTES);
        if needs_roll && let Some(writer) = self.active.remove(&table) {
            let file_ref = writer.finish()?;
            self.finished.push(BlobEntry {
                table,
                file: file_ref,
                created_ts: Timestamp::ZERO,
            });
        }
        if !self.active.contains_key(&table) {
            let id = lock_manifest(manifest).0.allocate()?;
            self.all_files.push(id);
            let writer = BlobFileWriter::create(self.vfs.as_ref(), id)?;
            self.active.insert(table, writer);
        }
        let writer = self.active.get_mut(&table).expect("writer inserted above");
        let bref = writer.append_blob(kind, bytes)?;
        self.payload_bytes = self.payload_bytes.saturating_add(bytes.len() as u64);
        Ok(bref)
    }

    /// Finishes and fsyncs all open `.blb` files and syncs the directory (called outside
    /// `CommitSection` during commit `prepare`). Idempotent if called again on retry.
    pub(crate) fn finish_and_sync(&mut self) -> Result<Vec<BlobEntry>> {
        let active = std::mem::take(&mut self.active);
        for (table, writer) in active {
            let file_ref = writer.finish()?;
            self.finished.push(BlobEntry {
                table,
                file: file_ref,
                created_ts: Timestamp::ZERO,
            });
        }
        if !self.finished.is_empty() {
            self.vfs.sync_dir()?;
        }
        Ok(self.finished.clone())
    }

    /// Marks the staged `.blb` files as handed off to WAL sequencing so dropping the `Txn` will
    /// not delete files that may now be referenced by a durable WAL record.
    pub(crate) fn mark_handed_off(&mut self) {
        self.handed_off = true;
    }

    /// Returns the finished `BlobEntry`s stamped with `commit_ts`.
    pub(crate) fn entries_at(&self, commit_ts: Timestamp) -> Vec<BlobEntry> {
        self.finished
            .iter()
            .map(|e| BlobEntry {
                table: e.table,
                file: e.file,
                created_ts: commit_ts,
            })
            .collect()
    }
}

impl Drop for StagedBlobs {
    fn drop(&mut self) {
        if self.handed_off {
            return;
        }
        self.active.clear();
        for &fid in &self.all_files {
            let _ = self.vfs.remove(&file_name(fid, FileKind::Blob));
        }
    }
}

#[derive(Default)]
struct BlobCatalogInner {
    /// All committed `.blb` files known to this engine (both manifested and pending-manifest).
    entries: BTreeMap<FileId, BlobEntry>,
    /// Committed `.blb` files not yet confirmed present in `MANIFEST`.
    pending_add: BTreeMap<FileId, BlobEntry>,
    /// Manifested `.blb` files observed unreferenced across all live/retained trees at `ts`.
    observed_dead: BTreeMap<FileId, Timestamp>,
    /// Active online-backup GC holds preventing blob retirement.
    gc_holds: usize,
}

/// Engine-wide leaf-locked catalog of committed `.blb` files (`ADR-0089`).
///
/// Lock rank: leaf (never calls into another engine lock or performs I/O while held).
#[derive(Default)]
pub(crate) struct BlobCatalog {
    // lock: leaf (committed blob metadata)
    inner: rizzdb_sync::sync::EngineMutex<BlobCatalogInner>,
}

/// RAII guard preventing blob GC while an online backup is capturing and exporting files.
pub(crate) struct BlobGcHold<'a> {
    catalog: &'a BlobCatalog,
}

impl Drop for BlobGcHold<'_> {
    fn drop(&mut self) {
        let mut inner = self
            .catalog
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.gc_holds = inner.gc_holds.saturating_sub(1);
    }
}

impl BlobCatalog {
    /// Records `.blb` files committed by a WAL transaction (not yet installed in `MANIFEST`).
    pub(crate) fn record_committed(&self, entries: impl IntoIterator<Item = BlobEntry>) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for e in entries {
            inner.observed_dead.remove(&e.file.id);
            inner.pending_add.insert(e.file.id, e);
            inner.entries.insert(e.file.id, e);
        }
    }

    /// Records `.blb` files that are already installed in `MANIFEST` (e.g., `bulk_load` or open).
    pub(crate) fn record_manifested(&self, entries: impl IntoIterator<Item = BlobEntry>) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for e in entries {
            inner.observed_dead.remove(&e.file.id);
            inner.pending_add.remove(&e.file.id);
            inner.entries.insert(e.file.id, e);
        }
    }

    /// Returns a snapshot of committed blobs not yet confirmed in `MANIFEST`.
    pub(crate) fn pending_add_entries(&self) -> Vec<BlobEntry> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.pending_add.values().copied().collect()
    }

    /// Returns committed `BlobEntry` records for `ids` known to this catalog (in `FileId` order).
    pub(crate) fn entries_for_ids(&self, ids: &HashSet<FileId>) -> Vec<BlobEntry> {
        if ids.is_empty() {
            return Vec::new();
        }
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut out: Vec<BlobEntry> = ids
            .iter()
            .filter_map(|id| inner.entries.get(id).copied())
            .collect();
        out.sort_unstable_by_key(|e| e.file.id);
        out
    }

    /// Marks `ids` as durably recorded in `MANIFEST`.
    pub(crate) fn confirm_manifested(&self, ids: &[FileId]) {
        if ids.is_empty() {
            return;
        }
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for id in ids {
            inner.pending_add.remove(id);
        }
    }

    /// Acquires a GC hold for the duration of an online backup.
    pub(crate) fn acquire_gc_hold(&self) -> BlobGcHold<'_> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.gc_holds = inner.gc_holds.saturating_add(1);
        BlobGcHold { catalog: self }
    }

    /// Returns all committed blobs with `created_ts <= ts` (used by online backup).
    pub(crate) fn entries_up_to(&self, ts: Timestamp) -> Vec<BlobEntry> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner
            .entries
            .values()
            .copied()
            .filter(|e| e.created_ts <= ts)
            .collect()
    }

    /// Updates `observed_dead` against `live_ids` scanned after `scan_ts`, and returns manifested
    /// blob ids whose `observed_dead_ts <= safe_ts` (eligible for `EditOp::RemoveBlobs`).
    pub(crate) fn collect_reclaimable(
        &self,
        live_ids: &HashSet<FileId>,
        scan_ts: Timestamp,
        safe_ts: Timestamp,
        manifested: &BTreeMap<FileId, BlobEntry>,
    ) -> Vec<FileId> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if inner.gc_holds > 0 {
            return Vec::new();
        }
        // Prune stale dead marks for files no longer in the manifest.
        inner
            .observed_dead
            .retain(|fid, _| manifested.contains_key(fid));
        let mut reclaimable = Vec::new();
        for (&fid, entry) in manifested {
            if live_ids.contains(&fid) || entry.created_ts > scan_ts {
                inner.observed_dead.remove(&fid);
                continue;
            }
            let dead_ts = *inner.observed_dead.entry(fid).or_insert(scan_ts);
            if dead_ts <= safe_ts {
                reclaimable.push(fid);
            }
        }
        reclaimable
    }

    /// Removes `ids` from the catalog after `EditOp::RemoveBlobs` succeeded.
    pub(crate) fn confirm_removed(&self, ids: &[FileId]) {
        if ids.is_empty() {
            return;
        }
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for id in ids {
            inner.entries.remove(id);
            inner.pending_add.remove(id);
            inner.observed_dead.remove(id);
        }
    }
}
