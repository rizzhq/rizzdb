//! Out-of-row blob file staging, engine catalog, and MVCC garbage collection (`ADR-0089`).

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use rizzdb_core::{
    BlobKind, BlobReader, BlobRef, ColumnId, Result, Row, TableDef, TableId, Timestamp, Value,
};
use rizzdb_log::blob::BlobFileWriter;
use rizzdb_log::files::{FileId, FileKind, file_name};
use rizzdb_log::manifest::BlobEntry;
use rizzdb_log::{Checkpointer, Vfs};

pub(crate) use rizzdb_store::blobs::{
    BLOB_FILE_TARGET_BYTES, BlobCatalog, blob_payload, check_row_value_sizes, check_value_size,
    resolve_row_owned, resolve_row_slots, resolve_slot_cow,
};

use crate::authority::lock_manifest;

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
    torn_error: Option<rizzdb_core::Error>,
}

impl std::fmt::Debug for StagedBlobs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StagedBlobs")
            .field("active_tables", &self.active.len())
            .field("finished", &self.finished.len())
            .field("all_files", &self.all_files.len())
            .field("payload_bytes", &self.payload_bytes)
            .field("handed_off", &self.handed_off)
            .field("torn", &self.torn_error.is_some())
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
            torn_error: None,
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
        let mut writer = match self.active.remove(&table) {
            Some(w) => w,
            None => {
                let id = lock_manifest(manifest).0.allocate()?;
                self.all_files.push(id);
                BlobFileWriter::create(self.vfs.as_ref(), id)?
            }
        };
        match writer.append_blob(kind, bytes) {
            Ok(bref) => {
                self.active.insert(table, writer);
                self.payload_bytes = self.payload_bytes.saturating_add(bytes.len() as u64);
                Ok(bref)
            }
            Err(e) => {
                // Never leave a torn writer in `self.active` where a retry would append behind a
                // partial record (`ADR-0089`). If no earlier blob was written to this file, clean
                // it up immediately; otherwise mark staging torn so commit cannot finalize it.
                let fid = writer.id();
                let had_prior = writer.blob_count() > 0;
                drop(writer);
                if had_prior {
                    self.torn_error.get_or_insert_with(|| e.clone());
                } else if self.vfs.remove(&file_name(fid, FileKind::Blob)).is_ok() {
                    self.all_files.retain(|id| *id != fid);
                }
                Err(e)
            }
        }
    }

    /// Finishes and fsyncs all open `.blb` files and syncs the directory (called outside
    /// `CommitSection` during commit `prepare`). Idempotent if called again on retry.
    pub(crate) fn finish_and_sync(&mut self) -> Result<Vec<BlobEntry>> {
        if let Some(err) = &self.torn_error {
            return Err(err.clone());
        }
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
