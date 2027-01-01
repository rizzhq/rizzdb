//! The chunked reads of [`crate::table::TableReader`] built once over a storage's three hold
//! primitives (`ChunkSource`): a chunk of row chains in `RowId` order, a chunk of keys in
//! key order, and a batch of point reads.
//! The cursors apply the projection and the filter; every primitive call is one lock hold of
//! the table walking at most the given number of items (ADR-0019), and no lock is held between
//! calls. Consistency between holds: the reader's pin keeps `ts` at or above the version
//! horizon, apply never changes versions at or below `ts`, and GC keeps the version visible at
//! any horizon at or below `ts`.

use rizzdb_core::{
    Batch, Column, Error, Key, KeyRange, Result, Row, RowId, TableDef, Timestamp, ValueRange,
};

#[cfg(feature = "testing")]
use crate::table::RowIdRange;
use crate::table::{ChunkedRead, Fetched, Projection, ReadChunk};

/// One hold's worth of row chains ([`ChunkSource::row_chunk`]).
#[derive(Debug, Default)]
pub(crate) struct RowsChunk {
    /// The visible rows among the chains walked, with their versions' commit timestamps.
    pub rows: Vec<(RowId, Timestamp, Row)>,
    /// The last chain walked (`None`: none).
    pub last: Option<RowId>,
    /// Chains of the range may remain after `last`.
    pub more: bool,
}

/// One hold's worth of keys ([`ChunkSource::key_chunk`]).
#[derive(Debug, Default)]
pub(crate) struct KeysChunk {
    /// The visible rows of the keys walked, in key order.
    pub rows: Vec<(RowId, Timestamp, Row)>,
    /// The last key walked (its encoded bytes), if keys of the range may remain.
    pub resume: Option<Key>,
}

/// The hold primitives a storage gives the generic cursors (crate-private).
pub(crate) trait ChunkSource: Send + Sync {
    /// Walks at most `max ≥ 1` row chains of `range` in `RowId` order under one hold.
    ///
    /// # Errors
    ///
    /// A storage read error.
    #[cfg(feature = "testing")]
    fn row_chunk(&self, ts: Timestamp, range: RowIdRange, max: usize) -> Result<RowsChunk>;

    /// Walks at most `max ≥ 1` entries of ordered index `index` in a non-empty `range` after
    /// `after` (exclusive) under one hold. With `slots` (a `Projection::Columns`' positions) a
    /// row needs to hold only those slots as [`rizzdb_core::Row::slot`] reads them (the LSM table
    /// decodes them projected); other storages return whole rows.
    ///
    /// # Errors
    ///
    /// A storage read error; `UnknownIndex`; an LSM owner without a row (`SnapshotTooOld`,
    /// `StorageCorrupted`).
    #[allow(clippy::too_many_arguments)]
    fn index_chunk(
        &self,
        ts: Timestamp,
        index: rizzdb_core::IndexId,
        range: &KeyRange,
        after: Option<&Key>,
        max: usize,
        slots: Option<&[usize]>,
        res: Option<&rizzdb_core::ctx::SharedResources>,
    ) -> Result<KeysChunk>;

    /// [`ChunkSource::index_chunk`] for a column projection, as a batch of `columns` in index
    /// order with the entry key to resume after: `None` where the storage has no fetch of columns
    /// (the caller reads rows and shapes them).
    ///
    /// # Errors
    ///
    /// As [`ChunkSource::index_chunk`].
    #[allow(clippy::too_many_arguments)]
    fn index_chunk_columns(
        &self,
        _ts: Timestamp,
        _index: rizzdb_core::IndexId,
        _range: &KeyRange,
        _after: Option<&Key>,
        _max: usize,
        _def: &rizzdb_core::TableDef,
        _columns: &[rizzdb_core::ColumnId],
        _res: Option<&rizzdb_core::ctx::SharedResources>,
    ) -> Result<Option<(Batch, Option<Key>)>> {
        Ok(None)
    }

    /// The visible rows among `ids` (ascending, at most [`ChunkSource::batch`] of them) under
    /// one hold; absent ids are omitted.
    ///
    /// # Errors
    ///
    /// A storage read error.
    #[cfg(feature = "testing")]
    fn ids_chunk(&self, ts: Timestamp, ids: &[RowId]) -> Result<Vec<(RowId, Timestamp, Row)>>;

    /// Ids per hold in [`multi_get`] (`TestHooks::work_batch`).
    #[cfg(feature = "testing")]
    fn batch(&self) -> usize;

    /// Out-of-row blob reader for resolving projected/filtered blob slots (`ADR-0089`).
    fn blob_reader(&self) -> Option<std::sync::Arc<dyn rizzdb_core::BlobReader>> {
        None
    }
}

/// Decoded row bytes one read chunk holds before it ends early: a chunk is bounded by bytes as
/// well as by its row count, so wide rows do not multiply the row bound into gigabytes before
/// the caller charges the query's memory pool (docs/internals/query-execution.md).
pub const CHUNK_BYTES: usize = 4 << 20;

/// Byte cap for a single index/row read chunk given optional statement resource headroom:
/// caps at `CHUNK_BYTES.min(remaining / 2)` so downstream operators retain headroom while
/// callers always guarantee at least one row of forward progress per non-empty chunk.
pub(crate) fn chunk_byte_cap(res: Option<&rizzdb_core::ctx::SharedResources>) -> usize {
    match res
        .filter(|r| r.is_some())
        .and_then(|r| r.get().remaining_bytes())
    {
        Some(rem) => CHUNK_BYTES.min(rem / 2),
        None => CHUNK_BYTES,
    }
}

/// Estimated materialized bytes of `row` including out-of-row blobs in `slots` (or all blobs
/// when `slots` is `None`).
pub(crate) fn row_projected_bytes(row: &rizzdb_core::Row, slots: Option<&[usize]>) -> usize {
    let blob_bytes: usize = row
        .blobs()
        .iter()
        .filter(|&&(slot, _, _)| match slots {
            Some(wanted) => wanted.contains(&usize::from(slot)),
            None => true,
        })
        .map(|&(_, _, b)| usize::try_from(b.len).unwrap_or(usize::MAX))
        .fold(0usize, usize::saturating_add);
    rizzdb_core::query_memory::row_entry_bytes(row).saturating_add(blob_bytes)
}

/// The byte bound of one chunk read (defaults to [`CHUNK_BYTES`]); the chunk's reader polls the
/// statement's cancellation between chunks.
pub struct ChunkBytes {
    held: usize,
    cap: usize,
}

impl Default for ChunkBytes {
    fn default() -> Self {
        Self::with_cap(CHUNK_BYTES)
    }
}

impl ChunkBytes {
    /// Creates a chunk byte counter capped at `cap` bytes (e.g. from `chunk_byte_cap`).
    #[must_use]
    pub fn with_cap(cap: usize) -> Self {
        Self { held: 0, cap }
    }

    /// Counts `row`; `true` once the chunk holds at least `cap` bytes.
    pub fn add(&mut self, row: &rizzdb_core::Row) -> bool {
        self.held = self.held.saturating_add(row_projected_bytes(row, None));
        self.held >= self.cap
    }
}

/// `Unsupported` for `max == 0` (a chunk of no items would claim the end of the table).
pub fn check_chunk_max(max: usize) -> Result<()> {
    if max == 0 {
        return Err(Error::Unsupported {
            message: "a chunk of 0 items".to_owned(),
        });
    }
    Ok(())
}

/// Checks a read's arguments: projected column ids exist in the definition, the filter's type
/// matches its column (`TypeMismatch`); a filter needs a table definition.
///
/// # Errors
///
/// `UnknownColumnName`, `TypeMismatch`, `Unsupported`.
pub fn check_read(projection: Projection<'_>, filter: &[ValueRange]) -> Result<()> {
    match projection {
        Projection::Rows => match filter {
            [] => Ok(()),
            _ => Err(Error::Unsupported {
                message: "a filtered read of whole rows (the filter needs a projection's \
                          definition)"
                    .to_owned(),
            }),
        },
        Projection::FilteredRows { def } => {
            column_positions(def, &[], filter)?;
            Ok(())
        }
        Projection::Columns { def, columns } => {
            column_positions(def, columns, filter)?;
            Ok(())
        }
    }
}

/// The positions of `columns` in `def`, after the checks of [`check_read`].
///
/// # Errors
///
/// `UnknownColumnName`, `TypeMismatch`.
pub fn column_positions(
    def: &TableDef,
    columns: &[rizzdb_core::ColumnId],
    filter: &[ValueRange],
) -> Result<Vec<usize>> {
    let unknown = |c: usize| Error::UnknownColumnName {
        name: format!("column {c}"),
    };
    let positions = columns
        .iter()
        .map(|c| {
            (c.index() < def.columns.len())
                .then_some(c.index())
                .ok_or_else(|| unknown(c.index()))
        })
        .collect::<Result<Vec<_>>>()?;
    for f in filter {
        let t = def
            .columns
            .get(f.column.index())
            .ok_or_else(|| unknown(f.column.index()))?
            .data_type;
        f.validate(t)?;
    }
    Ok(positions)
}

/// The slot positions a projected read needs (`None` for whole rows), after the checks of
/// [`check_read`] (no filter).
///
/// # Errors
///
/// As [`check_read`].
pub fn projected_slots(projection: Projection<'_>) -> Result<Option<Vec<usize>>> {
    match projection {
        Projection::Rows | Projection::FilteredRows { .. } => Ok(None),
        Projection::Columns { def, columns } => column_positions(def, columns, &[]).map(Some),
    }
}

/// Validates `text_filters` against `def`.
///
/// # Errors
///
/// `UnknownColumnName`, `TypeMismatch`.
pub fn validate_text_filters(
    def: &TableDef,
    text_filters: &[rizzdb_core::TextFilter],
) -> Result<()> {
    for f in text_filters {
        let t = def
            .columns
            .get(f.column.index())
            .ok_or_else(|| Error::UnknownColumnName {
                name: format!("column {}", f.column.index()),
            })?
            .data_type;
        f.validate(t)?;
    }
    Ok(())
}

/// Validates `json_filters` and `json_projs` against `def`.
///
/// # Errors
///
/// `UnknownColumnName`, `TypeMismatch`.
pub fn validate_json_pushdown(
    def: &TableDef,
    json_filters: &[rizzdb_core::JsonPathFilter],
    json_projs: &[rizzdb_core::JsonPathProj],
) -> Result<()> {
    for f in json_filters {
        let t = def
            .columns
            .get(f.column.index())
            .ok_or_else(|| Error::UnknownColumnName {
                name: format!("column {}", f.column.index()),
            })?
            .data_type;
        if t != rizzdb_core::DataType::Json {
            return Err(Error::TypeMismatch { column: f.column });
        }
    }
    for p in json_projs {
        let t = def
            .columns
            .get(p.column.index())
            .ok_or_else(|| Error::UnknownColumnName {
                name: format!("column {}", p.column.index()),
            })?
            .data_type;
        if t != rizzdb_core::DataType::Json {
            return Err(Error::TypeMismatch { column: p.column });
        }
    }
    Ok(())
}

/// Puts rows into the shape of `projection`, keeping those that pass `filter` (NULL never matches).
pub(crate) fn shape(
    rows: Vec<(RowId, Timestamp, Row)>,
    projection: Projection<'_>,
    filter: &[ValueRange],
) -> Fetched {
    shape_with_json(rows, projection, filter, &[], &[], &[], None, None)
        .expect("shape without blobs is infallible")
}

/// Like [`shape`], resolving projected/filtered out-of-row blobs through `blobs` under `res`
/// (`ADR-0089`).
pub(crate) fn shape_with_blobs(
    rows: Vec<(RowId, Timestamp, Row)>,
    projection: Projection<'_>,
    filter: &[ValueRange],
    blobs: Option<&dyn rizzdb_core::BlobReader>,
    res: Option<&rizzdb_core::ctx::SharedResources>,
) -> Result<Fetched> {
    shape_with_json(rows, projection, filter, &[], &[], &[], blobs, res)
}

fn resolve_slot_opt<'a>(
    row: &'a Row,
    def: &'a TableDef,
    c: rizzdb_core::ColumnId,
    blobs: Option<&dyn rizzdb_core::BlobReader>,
    budget: &mut rizzdb_core::ReadBudget,
) -> Result<std::borrow::Cow<'a, rizzdb_core::Value>> {
    if row.has_blobs()
        && !def.is_dropped(c)
        && let Some((_, bref)) = row.blob_at(c.index())
    {
        let reader = blobs.ok_or_else(|| {
            Error::storage_corrupted(
                format!("table {}", def.id),
                bref.offset,
                format!(
                    "out-of-row blob ref (file {}, offset {}) read without BlobReader",
                    bref.file_id, bref.offset
                ),
            )
        })?;
        return crate::blobs::resolve_slot_cow_budgeted(row, def, c, reader, budget);
    }
    Ok(std::borrow::Cow::Borrowed(row.slot(def, c)))
}

#[allow(clippy::too_many_arguments)]
fn shape_with_json(
    rows: Vec<(RowId, Timestamp, Row)>,
    projection: Projection<'_>,
    filter: &[ValueRange],
    text_filters: &[rizzdb_core::TextFilter],
    json_filters: &[rizzdb_core::JsonPathFilter],
    json_projs: &[rizzdb_core::JsonPathProj],
    blobs: Option<&dyn rizzdb_core::BlobReader>,
    res: Option<&rizzdb_core::ctx::SharedResources>,
) -> Result<Fetched> {
    let mut budget = rizzdb_core::ReadBudget::new(res.cloned().unwrap_or_default());
    match projection {
        Projection::Rows => Ok(Fetched::Rows(rows)),
        Projection::FilteredRows { def } => {
            if filter.is_empty() && text_filters.is_empty() && json_filters.is_empty() {
                return Ok(Fetched::Rows(rows));
            }
            let mut kept = Vec::with_capacity(rows.len());
            'rows: for (id, ts, row) in rows {
                for f in filter {
                    let v = resolve_slot_opt(&row, def, f.column, blobs, &mut budget)?;
                    if !f.matches(&v) {
                        continue 'rows;
                    }
                }
                for f in text_filters {
                    let v = resolve_slot_opt(&row, def, f.column, blobs, &mut budget)?;
                    if !f.matches(&v) {
                        continue 'rows;
                    }
                }
                for f in json_filters {
                    let v = resolve_slot_opt(&row, def, f.column, blobs, &mut budget)?;
                    if !f.matches(&v) {
                        continue 'rows;
                    }
                }
                kept.push((id, ts, row));
            }
            Ok(Fetched::Rows(kept))
        }
        Projection::Columns { def, columns } => {
            let mut out: Vec<Column> = columns
                .iter()
                .map(|c| Column::empty(def.columns[c.index()].data_type))
                .collect();
            for p in json_projs {
                out.push(Column::empty(p.target_type));
            }
            let mut row_ids = Vec::with_capacity(rows.len());
            'rows: for (id, _, row) in &rows {
                for f in filter {
                    let v = resolve_slot_opt(row, def, f.column, blobs, &mut budget)?;
                    if !f.matches(&v) {
                        continue 'rows;
                    }
                }
                for f in text_filters {
                    let v = resolve_slot_opt(row, def, f.column, blobs, &mut budget)?;
                    if !f.matches(&v) {
                        continue 'rows;
                    }
                }
                for f in json_filters {
                    let v = resolve_slot_opt(row, def, f.column, blobs, &mut budget)?;
                    if !f.matches(&v) {
                        continue 'rows;
                    }
                }
                row_ids.push(*id);
                for (col, c) in out.iter_mut().zip(columns) {
                    let v = resolve_slot_opt(row, def, *c, blobs, &mut budget)?;
                    col.push(&v);
                }
                for (p_idx, p) in json_projs.iter().enumerate() {
                    let v = resolve_slot_opt(row, def, p.column, blobs, &mut budget)?;
                    let extracted = p.eval(&v)?;
                    out[columns.len() + p_idx].push(&extracted);
                }
            }
            Ok(Fetched::Columns(Batch {
                row_ids,
                columns: out,
            }))
        }
    }
}

/// [`crate::table::TableReader::scan`] over `src`'s row chunks.
///
/// # Errors
///
/// As [`check_read`].
#[cfg(feature = "testing")]
pub(crate) fn scan_request<'a, S: ChunkSource + ?Sized>(
    src: &'a S,
    ts: Timestamp,
    req: crate::table::ScanRequest<'a, '_>,
) -> Result<Box<dyn ChunkedRead + 'a>> {
    check_read(req.projection, req.filter)?;
    if !req.text_filters.is_empty() || !req.json_filters.is_empty() || !req.json_projs.is_empty() {
        let Projection::Columns { def, .. } = req.projection else {
            return Err(Error::Unsupported {
                message: "a filtered read of whole rows (the filter needs a projection's \
                          definition)"
                    .to_owned(),
            });
        };
        validate_text_filters(def, req.text_filters)?;
        validate_json_pushdown(def, req.json_filters, req.json_projs)?;
    }
    Ok(Box::new(ScanCursor {
        src,
        ts,
        range: req.range,
        projection: req.projection,
        filter: req.filter.to_vec(),
        text_filters: req.text_filters.to_vec(),
        json_filters: req.json_filters.to_vec(),
        json_projs: req.json_projs.to_vec(),
        res: req.resources,
        done: false,
    }))
}

#[cfg(feature = "testing")]
struct ScanCursor<'a, S: ?Sized> {
    src: &'a S,
    ts: Timestamp,
    /// `after` advances with every chunk.
    range: RowIdRange,
    projection: Projection<'a>,
    filter: Vec<ValueRange>,
    text_filters: Vec<rizzdb_core::TextFilter>,
    json_filters: Vec<rizzdb_core::JsonPathFilter>,
    json_projs: Vec<rizzdb_core::JsonPathProj>,
    res: Option<rizzdb_core::ctx::SharedResources>,
    done: bool,
}

#[cfg(feature = "testing")]
impl<S: ChunkSource + ?Sized> ChunkedRead for ScanCursor<'_, S> {
    fn next_chunk(&mut self, max: usize) -> Result<ReadChunk> {
        check_chunk_max(max)?;
        if self.done {
            return Ok(ReadChunk {
                fetched: shape_with_json(
                    Vec::new(),
                    self.projection,
                    &[],
                    &[],
                    &[],
                    &self.json_projs,
                    None,
                    None,
                )?,
                examined_through: None,
                examined_key: None,
                more: false,
            });
        }
        let chunk = self.src.row_chunk(self.ts, self.range, max)?;
        if chunk.last.is_some() {
            self.range.after = chunk.last;
        }
        self.done = !chunk.more;
        Ok(ReadChunk {
            fetched: shape_with_json(
                chunk.rows,
                self.projection,
                &self.filter,
                &self.text_filters,
                &self.json_filters,
                &self.json_projs,
                self.src.blob_reader().as_deref(),
                self.res.as_ref(),
            )?,
            examined_through: chunk.last,
            examined_key: None,
            more: chunk.more,
        })
    }
}

/// [`crate::table::TableReader::index_range`] over `src`'s index chunks.
///
/// # Errors
///
/// As [`check_read`].
pub(crate) fn index_range<'a, S: ChunkSource + ?Sized>(
    src: &'a S,
    ts: Timestamp,
    index: rizzdb_core::IndexId,
    range: &'a KeyRange,
    projection: Projection<'a>,
    res: Option<&rizzdb_core::ctx::SharedResources>,
) -> Result<Box<dyn ChunkedRead + 'a>> {
    let slots = projected_slots(projection)?;
    Ok(Box::new(KeyCursor {
        src,
        ts,
        index,
        range,
        projection,
        slots,
        res: res.cloned(),
        after: None,
        adaptive_max: None,
        done: false,
    }))
}

struct KeyCursor<'a, S: ?Sized> {
    src: &'a S,
    ts: Timestamp,
    index: rizzdb_core::IndexId,
    range: &'a KeyRange,
    projection: Projection<'a>,
    slots: Option<Vec<usize>>,
    res: Option<rizzdb_core::ctx::SharedResources>,
    after: Option<Key>,
    /// Adaptive row-count cap learned when wide rows or out-of-row blobs truncate a chunk to stay
    /// within [`chunk_byte_cap`], avoiding repeated speculative retries on subsequent chunks.
    adaptive_max: Option<usize>,
    done: bool,
}

impl<S: ChunkSource + ?Sized> KeyCursor<'_, S> {
    fn update_adaptive_max(&mut self, max: usize, eff_max: usize, rows: usize, bytes: usize) {
        if self.done {
            return;
        }
        let cap = chunk_byte_cap(self.res.as_ref());
        if rows > 0 && rows < eff_max && bytes >= cap / 2 {
            self.adaptive_max = Some(rows);
        } else if let Some(a) = self.adaptive_max
            && rows == eff_max
            && bytes < cap / 4
        {
            let next = a.saturating_mul(2);
            self.adaptive_max = (next < max).then_some(next);
        }
    }
}

impl<S: ChunkSource + ?Sized> ChunkedRead for KeyCursor<'_, S> {
    fn next_chunk(&mut self, max: usize) -> Result<ReadChunk> {
        check_chunk_max(max)?;
        if self.done {
            return Ok(ReadChunk {
                fetched: shape(Vec::new(), self.projection, &[]),
                examined_through: None,
                examined_key: None,
                more: false,
            });
        }
        let eff_max = self.adaptive_max.map_or(max, |a| a.min(max).max(1));
        if let Projection::Columns { def, columns } = self.projection
            && let Some((batch, resume)) = self.src.index_chunk_columns(
                self.ts,
                self.index,
                self.range,
                self.after.as_ref(),
                eff_max,
                def,
                columns,
                self.res.as_ref(),
            )?
        {
            self.done = resume.is_none();
            self.after = resume;
            let bytes = rizzdb_core::query_memory::batch_bytes(&batch);
            self.update_adaptive_max(max, eff_max, batch.row_ids.len(), bytes);
            return Ok(ReadChunk {
                fetched: Fetched::Columns(batch),
                examined_through: None,
                examined_key: self.after.clone(),
                more: !self.done,
            });
        }
        let chunk = self.src.index_chunk(
            self.ts,
            self.index,
            self.range,
            self.after.as_ref(),
            eff_max,
            self.slots.as_deref(),
            self.res.as_ref(),
        )?;
        self.done = chunk.resume.is_none();
        self.after = chunk.resume;
        let chunk_bytes_est: usize = chunk
            .rows
            .iter()
            .map(|(_, _, r)| row_projected_bytes(r, self.slots.as_deref()))
            .fold(0usize, usize::saturating_add);
        self.update_adaptive_max(max, eff_max, chunk.rows.len(), chunk_bytes_est);
        Ok(ReadChunk {
            fetched: shape_with_blobs(
                chunk.rows,
                self.projection,
                &[],
                self.src.blob_reader().as_deref(),
                self.res.as_ref(),
            )?,
            examined_through: None,
            examined_key: self.after.clone(),
            more: !self.done,
        })
    }
}

/// [`crate::table::TableReader::multi_get`] over `src`'s point-read batches: at most
/// [`ChunkSource::batch`] ids per hold.
///
/// # Errors
///
/// As [`check_read`]; a storage read error.
#[cfg(feature = "testing")]
pub(crate) fn multi_get<S: ChunkSource + ?Sized>(
    src: &S,
    ts: Timestamp,
    ids: &[RowId],
    projection: Projection<'_>,
    res: Option<&rizzdb_core::ctx::SharedResources>,
) -> Result<Fetched> {
    // A real check (review of items 5–8b): one pass, cheaper than sorting.
    assert!(
        ids.windows(2).all(|w| w[0] < w[1]),
        "multi_get ids strictly ascending"
    );
    check_read(projection, &[])?;
    let mut rows = Vec::new();
    for chunk in ids.chunks(src.batch().max(1)) {
        rows.extend(src.ids_chunk(ts, chunk)?);
    }
    shape_with_blobs(rows, projection, &[], src.blob_reader().as_deref(), res)
}

/// Every row of an ordered-index range at `ts`, in index order (tests: the oracle reads).
///
/// # Errors
///
/// The first chunk's error.
#[cfg(all(test, not(loom)))]
pub(crate) fn collect_index_range(
    reader: &dyn crate::table::TableReader,
    ts: Timestamp,
    index: rizzdb_core::IndexId,
    range: &KeyRange,
) -> Result<Vec<(RowId, Row)>> {
    let mut cursor = reader.index_range(ts, index, range, Projection::Rows, None)?;
    let mut rows = Vec::new();
    loop {
        let chunk = cursor.next_chunk(rizzdb_sync::locks::WORK_BOUND)?;
        rows.extend(
            chunk
                .fetched
                .into_rows()
                .into_iter()
                .map(|(id, _, row)| (id, row)),
        );
        if !chunk.more {
            return Ok(rows);
        }
    }
}

/// About the bytes of overlaid key or index entries kept in a read buffer: the encoded key,
/// its `RowId` and an own row image's values (counted against the query's memory pool by
/// [`rizzdb_core::ReadBudget`]).
pub fn key_entries_bytes(entries: &[(rizzdb_core::Key, RowId, Option<Row>)]) -> usize {
    entries
        .iter()
        .map(|(key, _, own)| {
            let row = own
                .as_ref()
                .map_or(0, rizzdb_core::query_memory::row_entry_bytes);
            key.as_bytes()
                .len()
                .saturating_add(rizzdb_core::query_memory::VALUE_OVERHEAD + 16)
                .saturating_add(row)
        })
        .sum()
}
