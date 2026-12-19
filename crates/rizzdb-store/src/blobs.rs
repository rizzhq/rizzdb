//! Out-of-row blob catalog and pure row-blob helpers (`ADR-0089`).

use std::collections::{BTreeMap, HashSet};

use rizzdb_core::{
    BlobKind, BlobReader, ColumnId, Error, MAX_VALUE_BYTES, Result, Row, TableDef, Timestamp, Value,
};
use rizzdb_log::files::FileId;
use rizzdb_log::manifest::BlobEntry;

/// Target `.blb` file size before a transaction or bulk load rolls over to a fresh `.blb` file.
pub const BLOB_FILE_TARGET_BYTES: u64 = 64 << 20;

/// Checks that every inline `Text`/`Json`/`Bytes` value in `row` is within `MAX_VALUE_BYTES`.
pub fn check_row_value_sizes(row: &Row) -> Result<()> {
    for v in row.values() {
        check_value_size(v)?;
    }
    Ok(())
}

/// Checks that a single `Value` is within `MAX_VALUE_BYTES` (`1 GiB`).
#[inline]
pub fn check_value_size(v: &Value) -> Result<()> {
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
pub fn blob_payload(v: &Value, threshold: usize) -> Option<(BlobKind, &[u8])> {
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
pub fn resolve_slot_cow<'a>(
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
pub fn resolve_row_owned(row: Row, reader: &dyn BlobReader) -> Result<Row> {
    if !row.has_blobs() {
        return Ok(row);
    }
    let resolved = row.resolve_all(reader)?;
    debug_assert!(!resolved.has_blobs());
    Ok(resolved)
}

/// Resolves only the given `slots` of `row` into a new `Row` (preserving other blobs intact).
/// Returns `Cow::Borrowed(row)` when none of `slots` holds a `BlobRef`.
pub fn resolve_row_slots<'a>(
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
pub struct BlobCatalog {
    // lock: leaf (committed blob metadata)
    inner: rizzdb_sync::sync::EngineMutex<BlobCatalogInner>,
}

/// RAII guard preventing blob GC while an online backup is capturing and exporting files.
pub struct BlobGcHold<'a> {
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
    pub fn record_committed(&self, entries: impl IntoIterator<Item = BlobEntry>) {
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
    pub fn record_manifested(&self, entries: impl IntoIterator<Item = BlobEntry>) {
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
    pub fn pending_add_entries(&self) -> Vec<BlobEntry> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.pending_add.values().copied().collect()
    }

    /// Returns a snapshot of all committed `.blb` entries known to this catalog.
    pub fn all_entries(&self) -> Vec<BlobEntry> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.entries.values().copied().collect()
    }

    /// Returns committed `BlobEntry` records for `ids` known to this catalog (in `FileId` order).
    pub fn entries_for_ids(&self, ids: &HashSet<FileId>) -> Vec<BlobEntry> {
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

    /// Returns `true` if any `.blb` file is tracked, pending manifest registration, or awaiting GC.
    pub fn has_tracked_blobs(&self) -> bool {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        !inner.entries.is_empty()
            || !inner.pending_add.is_empty()
            || !inner.observed_dead.is_empty()
    }

    /// Marks `ids` as durably recorded in `MANIFEST`.
    pub fn confirm_manifested(&self, ids: &[FileId]) {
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
    pub fn acquire_gc_hold(&self) -> BlobGcHold<'_> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.gc_holds = inner.gc_holds.saturating_add(1);
        BlobGcHold { catalog: self }
    }

    /// Returns all committed blobs with `created_ts <= ts` (used by online backup).
    pub fn entries_up_to(&self, ts: Timestamp) -> Vec<BlobEntry> {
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
    pub fn collect_reclaimable(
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
    pub fn confirm_removed(&self, ids: &[FileId]) {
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
