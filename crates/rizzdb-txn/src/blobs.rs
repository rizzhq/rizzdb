//! Out-of-row blob file staging, engine catalog, and MVCC garbage collection (`ADR-0089`).

use rizzdb_core::FxSet;
use std::collections::BTreeMap;
use std::sync::Arc;

use rizzdb_core::{
    BlobKind, BlobReader, BlobRef, ColumnId, Result, Row, TableDef, TableId, Timestamp, Value,
};
use rizzdb_log::Vfs;
use rizzdb_log::blob::BlobFileWriter;
use rizzdb_log::files::{FileId, FileKind, file_name};
use rizzdb_log::manifest::BlobEntry;

pub(crate) use rizzdb_store::blobs::{
    BLOB_FILE_TARGET_BYTES, BlobCatalog, blob_payload, check_row_value_sizes, check_value_size,
    resolve_row_blobs_budgeted, resolve_row_owned, resolve_row_owned_budgeted, resolve_row_slots,
    resolve_row_slots_budgeted, resolve_slot_cow, resolve_slot_cow_budgeted,
};

use crate::authority::{ManifestMutex, lock_manifest};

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
                // blob-budget: write-path index maintenance uses caller-supplied BlobReader
                crate::txn::WriteOp::Insert(resolve_row_slots(r, cols, reader)?.into_owned())
            }
            crate::txn::WriteOp::Update(r, len) => {
                // blob-budget: write-path index maintenance uses caller-supplied BlobReader
                crate::txn::WriteOp::Update(resolve_row_slots(r, cols, reader)?.into_owned(), *len)
            }
            crate::txn::WriteOp::Patch(r, changed, len, base) => {
                // blob-budget: write-path index maintenance uses caller-supplied BlobReader
                crate::txn::WriteOp::Patch(
                    resolve_row_slots(r, cols, reader)?.into_owned(),
                    changed.clone(),
                    *len,
                    *base,
                )
            }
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
    file_pool: Arc<rizzdb_log::FilePool>,
    active: BTreeMap<TableId, BlobFileWriter>,
    finished: Vec<BlobEntry>,
    all_files: Vec<FileId>,
    payload_bytes: u64,
    handed_off: bool,
    torn_errors: Vec<(FileId, rizzdb_core::Error)>,
}

impl std::fmt::Debug for StagedBlobs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StagedBlobs")
            .field("active_tables", &self.active.len())
            .field("finished", &self.finished.len())
            .field("all_files", &self.all_files.len())
            .field("payload_bytes", &self.payload_bytes)
            .field("handed_off", &self.handed_off)
            .field("torn", &!self.torn_errors.is_empty())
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
    pub(crate) fn new(vfs: Arc<dyn Vfs>, file_pool: Arc<rizzdb_log::FilePool>) -> Self {
        Self {
            vfs,
            file_pool,
            active: BTreeMap::new(),
            finished: Vec::new(),
            all_files: Vec::new(),
            payload_bytes: 0,
            handed_off: false,
            torn_errors: Vec::new(),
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
    /// Also removes any `torn_errors` belonging strictly to dropped post-mark `.blb` files while
    /// preserving errors on pre-mark files.
    pub(crate) fn rollback_to(&mut self, mark: StagedBlobsMark) {
        self.payload_bytes = mark.payload_bytes;
        if self.all_files.len() <= mark.all_files_len {
            return;
        }
        let dropped: Vec<FileId> = self.all_files.split_off(mark.all_files_len);
        let dropped_set: FxSet<FileId> = dropped.iter().copied().collect();
        self.active.retain(|_, w| !dropped_set.contains(&w.id()));
        self.finished.retain(|e| !dropped_set.contains(&e.file.id));
        self.torn_errors
            .retain(|(fid, _)| !dropped_set.contains(fid));
        for fid in dropped {
            self.file_pool.forget(fid, FileKind::Blob);
            let _ = self.vfs.remove(&file_name(fid, FileKind::Blob));
        }
    }

    /// Returns true if [`externalize_row`] will externalize at least one non-PK, non-dropped
    /// column of `row` under `threshold`.
    pub(crate) fn row_will_externalize(def: &TableDef, row: &Row, threshold: usize) -> bool {
        row.values().iter().enumerate().any(|(i, v)| {
            let cid = ColumnId::new(u16::try_from(i).expect("columns fit u16"));
            !def.is_key_column(cid) && !def.is_dropped(cid) && blob_payload(v, threshold).is_some()
        })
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
        manifest: &ManifestMutex,
    ) -> Result<(Row, Vec<u16>)> {
        check_row_value_sizes(&row)?;
        if !Self::row_will_externalize(def, &row, threshold) {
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
        manifest: &ManifestMutex,
    ) -> Result<BlobRef> {
        let needs_roll = self.active.get(&table).is_some_and(|w| {
            w.bytes_written() >= BLOB_FILE_TARGET_BYTES
                || (w.blob_count() > 0 && rizzdb_log::probe::buggify("blobs.force_rollover"))
        });
        if needs_roll && let Some(writer) = self.active.remove(&table) {
            let fid = writer.id();
            match writer.finish() {
                Ok(file_ref) => {
                    self.finished.push(BlobEntry {
                        table,
                        file: file_ref,
                        created_ts: Timestamp::ZERO,
                    });
                }
                Err(e) => {
                    rizzdb_log::probe::code_probe("blobs.rollover_finish_error");
                    self.torn_errors.push((fid, e.clone()));
                    return Err(e);
                }
            }
        }
        let mut writer = match self.active.remove(&table) {
            Some(w) => w,
            None => {
                let id = lock_manifest(manifest).allocate()?;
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
                    self.torn_errors.push((fid, e.clone()));
                } else {
                    self.file_pool.forget(fid, FileKind::Blob);
                    if self.vfs.remove(&file_name(fid, FileKind::Blob)).is_ok() {
                        self.all_files.retain(|id| *id != fid);
                    }
                }
                Err(e)
            }
        }
    }

    /// Finishes and fsyncs all open `.blb` files and syncs the directory (called outside
    /// `CommitSection` during commit `prepare`). Idempotent if called again on retry.
    pub(crate) fn finish_and_sync(&mut self) -> Result<Vec<BlobEntry>> {
        if let Some((_, err)) = self.torn_errors.first() {
            return Err(err.clone());
        }
        let active = std::mem::take(&mut self.active);
        for (table, writer) in active {
            let fid = writer.id();
            match writer.finish() {
                Ok(file_ref) => {
                    self.finished.push(BlobEntry {
                        table,
                        file: file_ref,
                        created_ts: Timestamp::ZERO,
                    });
                }
                Err(e) => {
                    rizzdb_log::probe::code_probe("blobs.finish_sync_error");
                    self.torn_errors.push((fid, e.clone()));
                    return Err(e);
                }
            }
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

    /// Remaps every staged [`TableId`] in `active` and `finished` blob entries to its dense
    /// committed ID at the start of `commit_with_ddl` (`ADR-0060`).
    pub(crate) fn remap_staged_tables(&mut self, base_table_count: u32) -> Option<()> {
        let mut new_active = BTreeMap::new();
        for (table, writer) in std::mem::take(&mut self.active) {
            new_active.insert(table.remap_staged(base_table_count)?, writer);
        }
        self.active = new_active;
        for entry in &mut self.finished {
            entry.table = entry.table.remap_staged(base_table_count)?;
        }
        Some(())
    }
}

impl Drop for StagedBlobs {
    fn drop(&mut self) {
        if self.handed_off {
            return;
        }
        self.active.clear();
        for &fid in &self.all_files {
            self.file_pool.forget(fid, FileKind::Blob);
            let _ = self.vfs.remove(&file_name(fid, FileKind::Blob));
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use crate::{Engine, EngineConfig};
    use rizzdb_core::Error;
    use rizzdb_log::SimVfs;

    #[test]
    fn rollback_to_clears_post_mark_torn_error_and_preserves_pre_mark_torn_error() {
        let vfs = Arc::new(SimVfs::new(4242));
        let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
        let manifest = &engine.inner.checkpoint.manifest;
        let mut staged =
            StagedBlobs::new(vfs.clone(), Arc::clone(engine.inner.lsm_env.files.pool()));
        let t1 = TableId::new(1);
        let t2 = TableId::new(2);

        // Scenario 1: Savepoint taken BEFORE any blob file exists on `t1`. Inside savepoint,
        // first blob succeeds, second blob hits VFS write fault (sets torn_errors on new file).
        // Rolling back to `mark` deletes the new file and must clear `torn_errors` so
        // `finish_and_sync` succeeds.
        let mark = staged.mark();
        let _b1 = staged
            .append_blob(t1, BlobKind::Bytes, b"first-blob-ok", manifest)
            .expect("first blob succeeds");
        vfs.fail_writes(1.0);
        let err = staged
            .append_blob(t1, BlobKind::Bytes, b"second-blob-fails", manifest)
            .expect_err("injected write fault must fail");
        vfs.fail_writes(0.0);
        assert!(matches!(err, Error::Io(_)));
        assert!(staged.finish_and_sync().is_err(), "torn before rollback");

        staged.rollback_to(mark);
        let entries = staged
            .finish_and_sync()
            .expect("rollback_to must clear post-mark torn_error");
        assert!(entries.is_empty());

        // Scenario 2: File on `t1` created BEFORE savepoint; inside savepoint, a new post-mark
        // file on `t2` tears FIRST, and then the pre-mark file on `t1` tears SECOND. Rolling back
        // to `mark2` drops `t2`'s post-mark file but MUST preserve `t1`'s pre-mark torn error.
        let _pre = staged
            .append_blob(t1, BlobKind::Bytes, b"pre-mark-blob", manifest)
            .expect("pre-mark blob succeeds");
        let mark2 = staged.mark();
        let _post_t2 = staged
            .append_blob(t2, BlobKind::Bytes, b"post-mark-t2-ok", manifest)
            .expect("post-mark t2 blob succeeds");
        vfs.fail_writes(1.0);
        let _ = staged
            .append_blob(t2, BlobKind::Bytes, b"tears-post-mark-t2", manifest)
            .expect_err("injected write fault must fail on t2");
        let _ = staged
            .append_blob(t1, BlobKind::Bytes, b"tears-pre-mark-t1", manifest)
            .expect_err("injected write fault must fail on t1");
        vfs.fail_writes(0.0);
        staged.rollback_to(mark2);
        assert!(
            staged.finish_and_sync().is_err(),
            "pre-mark file on t1 remains torn even after post-mark torn file on t2 was rolled back"
        );
    }
}
