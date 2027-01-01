//! Streaming row-scan cursors (`LsmRowScan` and `LsmFilteredRowScan`) over the LSM row tree.

use std::ops::Bound;

use rizzdb_core::{Error, Result, RowId, TableDef, Timestamp, Value, ValueRange};
use rizzdb_lsm::key::row_key;
use rizzdb_lsm::{MergeCursor, RunValue};

use crate::authority::assert_outside_commit_section;
use crate::table::{ChunkedRead, Fetched, Projection, RowIdRange};

use super::{LsmAuthority, LsmRoot, ReleaseBlobBudget, row_id};

/// Walks at most `max ≥ 1` keys of `cursor` (the row tree) at `ts`, stopping after `until`;
/// `pending` holds a key read but not yet taken (the first key of the next chunk).
pub(super) fn walk_rows(
    cursor: &mut MergeCursor,
    pending: &mut Option<rizzdb_lsm::KeyVersion>,
    ts: Timestamp,
    until: Option<RowId>,
    max: usize,
    byte_cap: usize,
) -> Result<crate::chunked::RowsChunk> {
    let mut chunk = crate::chunked::RowsChunk::default();
    let mut bytes = crate::chunked::ChunkBytes::with_cap(byte_cap);
    let mut visited = 0;
    loop {
        let kv = match pending.take() {
            Some(kv) => kv,
            None => match cursor.next_key(ts)? {
                Some(kv) => kv,
                None => return Ok(chunk), // the end of the tree: `more` stays false
            },
        };
        let seq = rizzdb_lsm::key::row_sequence(&kv.key).ok_or_else(|| {
            Error::storage_corrupted(
                "lsm-row-tree".to_owned(),
                0,
                format!("row key length {} != 8", kv.key.len()),
            )
        })?;
        if until.is_some_and(|u| seq > u.sequence) {
            return Ok(chunk);
        }
        if visited == max {
            *pending = Some(kv);
            chunk.more = true;
            return Ok(chunk);
        }
        visited += 1;
        chunk.last = Some(row_id(seq));
        if let Some((t, Some(RunValue::Row(row)))) = kv.version {
            let full = bytes.add(&row);
            chunk.rows.push((row_id(seq), t, row));
            if full {
                chunk.more = true;
                return Ok(chunk);
            }
        }
    }
}

/// One-pass whole-row scan over an LSM row tree reading blocks outside the cache and checking
/// pushed [`ValueRange`] predicates on projected slots before decoding non-matching rows.
pub(super) struct LsmFilteredRowScan<'a> {
    _root: rizzdb_sync::sync::Arc<LsmRoot>,
    blob_reader: std::sync::Arc<dyn rizzdb_core::BlobReader>,
    budgeted_blobs: Option<std::sync::Arc<rizzdb_core::BudgetedBlobReader>>,
    cursor: MergeCursor,
    ts: Timestamp,
    table_id: rizzdb_core::TableId,
    slots: Vec<usize>,
    checks: Vec<(usize, ValueRange, &'a Value)>,
    vals_buf: Vec<Option<Value>>,
    key_buf: Vec<u8>,
    done: bool,
}

impl<'a> LsmFilteredRowScan<'a> {
    pub(super) fn open(
        table: &LsmAuthority,
        ts: Timestamp,
        def: &'a TableDef,
        filter: &[ValueRange],
        res: Option<&rizzdb_core::ctx::SharedResources>,
    ) -> Result<Box<dyn ChunkedRead + 'a>> {
        crate::chunked::check_read(Projection::FilteredRows { def }, filter)?;
        let mut slots = Vec::new();
        let mut checks = Vec::with_capacity(filter.len());
        let mut empty = false;
        for range in filter {
            if def.is_dropped(range.column) {
                empty = true;
                break;
            }
            let slot = range.column.index();
            let pos = match slots.iter().position(|&s| s == slot) {
                Some(p) => p,
                None => {
                    let p = slots.len();
                    slots.push(slot);
                    p
                }
            };
            checks.push((pos, range.clone(), def.default_of(range.column)));
        }
        let root = table.load();
        let cursor = MergeCursor::new_lazy(&root.row_mems(), root.version.rows())?;
        let vals_buf = Vec::with_capacity(slots.len());
        let budgeted_blobs = res.map(|r| {
            std::sync::Arc::new(rizzdb_core::BudgetedBlobReader::new(
                table.env.files.blob_reader(),
                r.clone(),
            ))
        });
        let blob_reader: std::sync::Arc<dyn rizzdb_core::BlobReader> = match &budgeted_blobs {
            Some(b) => std::sync::Arc::clone(b) as std::sync::Arc<dyn rizzdb_core::BlobReader>,
            None => table.env.files.blob_reader(),
        };
        Ok(Box::new(Self {
            _root: root,
            blob_reader,
            budgeted_blobs,
            cursor,
            ts,
            table_id: table.def.id,
            slots,
            checks,
            vals_buf,
            key_buf: Vec::with_capacity(8),
            done: empty,
        }))
    }
}

impl ChunkedRead for LsmFilteredRowScan<'_> {
    fn next_chunk(&mut self, max: usize) -> Result<crate::table::ReadChunk> {
        crate::chunked::check_chunk_max(max)?;
        assert_outside_commit_section();
        let _release = ReleaseBlobBudget(self.budgeted_blobs.as_deref());
        if self.done {
            return Ok(crate::table::ReadChunk {
                fetched: Fetched::Rows(Vec::new()),
                examined_through: None,
                examined_key: None,
                more: false,
            });
        }
        let mut rows = Vec::new();
        let byte_cap =
            crate::chunked::chunk_byte_cap(self.budgeted_blobs.as_deref().map(|b| b.resources()));
        let mut bytes = crate::chunked::ChunkBytes::with_cap(byte_cap);
        let mut last = None;
        let mut visited = 0;
        let slots = &self.slots;
        let checks = &self.checks;
        let vals_buf = &mut self.vals_buf;
        let table_id = self.table_id;
        let blob_reader = self.blob_reader.as_ref();
        let budgeted_blobs = self.budgeted_blobs.as_deref();
        while visited < max {
            let next = self
                .cursor
                .next_key_filtered_row(self.ts, &mut self.key_buf, |e| {
                    if checks.is_empty() {
                        return Ok(true);
                    }
                    let is_put = e
                        .value_columns_into_with_blobs(slots, vals_buf, Some(blob_reader))
                        .map_err(|err| {
                            err.into_error(|reason| {
                                Error::storage_corrupted(format!("table {table_id}"), 0, reason)
                            })
                        })?;
                    let matched = is_put
                        && checks.iter().all(|(pos, range, default)| {
                            let v = vals_buf[*pos].as_ref().unwrap_or(default);
                            range.matches(v)
                        });
                    // Release temporary filter-evaluation blob values immediately so rejected
                    // (and already-checked) rows never accumulate blob reservations across a chunk.
                    vals_buf.clear();
                    if let Some(b) = budgeted_blobs {
                        b.release_all();
                    }
                    Ok(matched)
                })?;
            let Some(matched) = next else {
                self.done = true;
                return Ok(crate::table::ReadChunk {
                    fetched: Fetched::Rows(rows),
                    examined_through: last,
                    examined_key: None,
                    more: false,
                });
            };
            let seq = rizzdb_lsm::key::row_sequence(&self.key_buf).ok_or_else(|| {
                Error::storage_corrupted(
                    format!("table {table_id}"),
                    0,
                    format!("row key length {} != 8", self.key_buf.len()),
                )
            })?;
            visited += 1;
            last = Some(row_id(seq));
            if let Some((t, row)) = matched {
                let full = bytes.add(&row);
                rows.push((row_id(seq), t, row));
                if full {
                    break;
                }
            }
        }
        Ok(crate::table::ReadChunk {
            fetched: Fetched::Rows(rows),
            examined_through: last,
            examined_key: None,
            more: true,
        })
    }
}

/// A row-tree scan of an LSM table: one root and one merge
/// cursor for the read's life, so a stream keeps its position (and the root's runs) between
/// chunks instead of loading a root and seeking a new cursor per chunk.
pub(super) struct LsmRowScan<'a> {
    _root: rizzdb_sync::sync::Arc<LsmRoot>,
    blob_reader: std::sync::Arc<dyn rizzdb_core::BlobReader>,
    res: Option<rizzdb_core::ctx::SharedResources>,
    cursor: MergeCursor,
    /// The key read past the previous chunk's end.
    pending: Option<rizzdb_lsm::KeyVersion>,
    ts: Timestamp,
    until: Option<RowId>,
    projection: Projection<'a>,
    filter: Vec<ValueRange>,
    done: bool,
}

impl<'a> LsmRowScan<'a> {
    pub(super) fn open(
        table: &LsmAuthority,
        ts: Timestamp,
        range: RowIdRange,
        projection: Projection<'a>,
        filter: &[ValueRange],
        res: Option<&rizzdb_core::ctx::SharedResources>,
    ) -> Result<Box<dyn ChunkedRead + 'a>> {
        crate::chunked::check_read(projection, filter)?;
        let root = table.load();
        let from = range.after.map(|id| row_key(id.sequence));
        let bound = from
            .as_ref()
            .map_or(Bound::Unbounded, |k| Bound::Excluded(&k[..]));
        let cursor = MergeCursor::new(&root.row_mems(), root.version.rows(), bound)?;
        Ok(Box::new(LsmRowScan {
            _root: root,
            blob_reader: table.env.files.blob_reader(),
            res: res.cloned(),
            cursor,
            pending: None,
            ts,
            until: range.until,
            projection,
            filter: filter.to_vec(),
            done: false,
        }))
    }
}

impl ChunkedRead for LsmRowScan<'_> {
    fn next_chunk(&mut self, max: usize) -> Result<crate::table::ReadChunk> {
        crate::chunked::check_chunk_max(max)?;
        assert_outside_commit_section();
        if self.done {
            return Ok(crate::table::ReadChunk {
                fetched: crate::chunked::shape(Vec::new(), self.projection, &[]),
                examined_through: None,
                examined_key: None,
                more: false,
            });
        }
        let byte_cap = crate::chunked::chunk_byte_cap(self.res.as_ref());
        let chunk = walk_rows(
            &mut self.cursor,
            &mut self.pending,
            self.ts,
            self.until,
            max,
            byte_cap,
        )?;
        self.done = !chunk.more;
        Ok(crate::table::ReadChunk {
            fetched: crate::chunked::shape_with_blobs(
                chunk.rows,
                self.projection,
                &self.filter,
                Some(self.blob_reader.as_ref()),
                self.res.as_ref(),
            )?,
            examined_through: chunk.last,
            examined_key: None,
            more: chunk.more,
        })
    }
}
