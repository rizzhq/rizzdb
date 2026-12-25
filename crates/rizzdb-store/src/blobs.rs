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
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::borrow::Cow;
    use std::collections::HashMap;

    use rizzdb_core::{
        BlobRef, ColumnDef, DataType, Evolution, Json, TableConstraints, TableId, TableStorage,
    };
    use rizzdb_log::files::FileRef;

    use super::*;

    struct MapBlobReader(HashMap<(u64, u64), Value>);

    impl BlobReader for MapBlobReader {
        fn read_blob(&self, _kind: BlobKind, bref: BlobRef) -> Result<Value> {
            self.0
                .get(&(bref.file_id, bref.offset))
                .cloned()
                .ok_or_else(|| Error::CheckpointCorrupted {
                    file: "blob".to_owned(),
                    reason: "missing test blob".to_owned(),
                })
        }
    }

    fn blob_entry(id: u64, created_ts: u64) -> BlobEntry {
        BlobEntry {
            table: TableId::new(1),
            file: FileRef {
                id: FileId(id),
                len: 128,
                footer_crc: 7,
            },
            created_ts: Timestamp::new(created_ts),
        }
    }

    #[test]
    fn blob_payload_and_size_checks() {
        assert_eq!(BLOB_FILE_TARGET_BYTES, 64 * 1024 * 1024);

        let text = Value::text("123456");
        let json = Value::Json(Json::parse(r#"{"a":123}"#).unwrap());
        let bytes = Value::Bytes(vec![1u8, 2, 3, 4, 5, 6].into());

        assert!(check_value_size(&text).is_ok());
        assert!(check_value_size(&json).is_ok());
        assert!(check_value_size(&bytes).is_ok());
        assert!(check_value_size(&Value::Int64(42)).is_ok());
        assert!(
            check_row_value_sizes(&Row::new(vec![text.clone(), json.clone(), bytes.clone()]))
                .is_ok()
        );

        // Threshold comparison is strictly greater (`>`).
        assert!(blob_payload(&text, 6).is_none());
        assert_eq!(
            blob_payload(&text, 5),
            Some((BlobKind::Text, b"123456".as_slice()))
        );
        let json_len = match &json {
            Value::Json(j) => j.as_str().len(),
            _ => unreachable!(),
        };
        assert!(blob_payload(&json, json_len).is_none());
        assert_eq!(
            blob_payload(&json, json_len - 1).map(|(k, _)| k),
            Some(BlobKind::Json)
        );
        assert!(blob_payload(&bytes, 6).is_none());
        assert_eq!(
            blob_payload(&bytes, 5),
            Some((BlobKind::Bytes, [1u8, 2, 3, 4, 5, 6].as_slice()))
        );
        assert!(blob_payload(&Value::Int64(1), 0).is_none());
    }

    #[test]
    fn resolve_helpers_materialize_only_requested_blob_slots() {
        let def = TableDef {
            id: TableId::new(1),
            name: "t".to_owned(),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "a".to_owned(),
                    data_type: DataType::Text,
                    nullable: true,
                },
                ColumnDef {
                    name: "b".to_owned(),
                    data_type: DataType::Bytes,
                    nullable: true,
                },
            ],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: None,
            storage: TableStorage::default(),
            evolution: Evolution::default(),
            constraints: TableConstraints::default(),
        };
        let ref_a = BlobRef {
            file_id: 10,
            offset: 16,
            len: 5,
            crc: 1,
        };
        let ref_b = BlobRef {
            file_id: 10,
            offset: 64,
            len: 3,
            crc: 2,
        };
        let mut map = HashMap::new();
        map.insert((10, 16), Value::text("hello"));
        map.insert((10, 64), Value::Bytes(vec![9, 8, 7].into()));
        let reader = MapBlobReader(map);

        let inline = Row::new(vec![Value::Int64(1), Value::text("in"), Value::Null]);
        assert!(matches!(
            resolve_slot_cow(&inline, &def, ColumnId::new(1), &reader).unwrap(),
            Cow::Borrowed(_)
        ));
        assert_eq!(resolve_row_owned(inline.clone(), &reader).unwrap(), inline);
        assert!(matches!(
            resolve_row_slots(&inline, &[ColumnId::new(1)], &reader).unwrap(),
            Cow::Borrowed(_)
        ));

        let with_blobs = Row::with_blobs(
            vec![Value::Int64(2), Value::Null, Value::Null],
            vec![(1, BlobKind::Text, ref_a), (2, BlobKind::Bytes, ref_b)],
        );
        assert_eq!(
            resolve_slot_cow(&with_blobs, &def, ColumnId::new(1), &reader)
                .unwrap()
                .into_owned(),
            Value::text("hello")
        );
        assert!(matches!(
            resolve_row_slots(&with_blobs, &[ColumnId::ZERO], &reader).unwrap(),
            Cow::Borrowed(_)
        ));

        let partial = resolve_row_slots(&with_blobs, &[ColumnId::new(1)], &reader)
            .unwrap()
            .into_owned();
        assert_eq!(partial.values()[1], Value::text("hello"));
        assert!(partial.blob_at(1).is_none());
        assert_eq!(partial.blob_at(2), Some((BlobKind::Bytes, ref_b)));

        let full = resolve_row_owned(with_blobs, &reader).unwrap();
        assert!(!full.has_blobs());
        assert_eq!(full.values()[1], Value::text("hello"));
        assert_eq!(full.values()[2], Value::Bytes(vec![9, 8, 7].into()));
    }

    #[test]
    fn blob_catalog_tracks_pending_manifested_holds_and_reclamation() {
        let cat = BlobCatalog::default();
        assert!(!cat.has_tracked_blobs());

        let b1 = blob_entry(10, 5);
        let b2 = blob_entry(11, 8);
        let b3 = blob_entry(12, 12);

        cat.record_committed([b1, b2]);
        assert!(cat.has_tracked_blobs());
        assert_eq!(cat.pending_add_entries(), vec![b1, b2]);
        assert_eq!(cat.all_entries(), vec![b1, b2]);

        let ids: HashSet<FileId> = [FileId(11), FileId(99)].into_iter().collect();
        assert_eq!(cat.entries_for_ids(&ids), vec![b2]);
        assert_eq!(cat.entries_up_to(Timestamp::new(5)), vec![b1]);
        assert_eq!(cat.entries_up_to(Timestamp::new(8)), vec![b1, b2]);

        cat.confirm_manifested(&[FileId(10)]);
        assert_eq!(cat.pending_add_entries(), vec![b2]);

        cat.record_manifested([b2, b3]);
        assert!(cat.pending_add_entries().is_empty());
        assert_eq!(cat.all_entries(), vec![b1, b2, b3]);

        let manifested: BTreeMap<FileId, BlobEntry> =
            [(FileId(10), b1), (FileId(11), b2), (FileId(12), b3)]
                .into_iter()
                .collect();
        let live: HashSet<FileId> = [FileId(11)].into_iter().collect();

        // While a backup GC hold is active, nothing is reclaimable.
        let hold = cat.acquire_gc_hold();
        assert!(
            cat.collect_reclaimable(&live, Timestamp::new(10), Timestamp::new(10), &manifested)
                .is_empty()
        );
        drop(hold);

        // At scan_ts = 10, safe_ts = 9: b1 is observed dead at 10 (> safe_ts 9), b2 is live,
        // and b3 was created at 12 (> scan_ts 10), so none are reclaimable yet.
        assert!(
            cat.collect_reclaimable(&live, Timestamp::new(10), Timestamp::new(9), &manifested)
                .is_empty()
        );
        // Once safe_ts advances to 10, b1 (observed dead at 10 <= 10) becomes reclaimable;
        // b2 stays live and b3 (created_ts 12 > scan_ts 10) stays protected.
        assert_eq!(
            cat.collect_reclaimable(&live, Timestamp::new(10), Timestamp::new(10), &manifested),
            vec![FileId(10)]
        );

        cat.confirm_removed(&[FileId(10), FileId(11), FileId(12)]);
        assert!(!cat.has_tracked_blobs());
        assert!(cat.all_entries().is_empty());
    }
}
