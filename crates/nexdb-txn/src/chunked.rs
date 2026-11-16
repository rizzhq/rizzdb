//! The chunked reads of [`crate::table::TableReader`] (Phase 21 spec, "Types and interfaces";
//! work item 5) built once over a storage's three hold primitives ([`ChunkSource`]): a chunk
//! of row chains in `RowId` order, a chunk of keys in key order, and a batch of point reads.
//! The cursors apply the projection and the filter; every primitive call is one lock hold of
//! the table walking at most the given number of items (ADR 0019), and no lock is held between
//! calls. Consistency between holds: the reader's pin keeps `ts` at or above the version
//! horizon, apply never changes versions at or below `ts`, and GC keeps the version visible at
//! any horizon at or below `ts`.

use nexdb_core::{
    Batch, Column, EncodedKeyRange, Error, Key, Result, Row, RowId, TableDef, Timestamp, ValueRange,
};

use crate::table::{ChunkedRead, Fetched, Projection, ReadChunk, RowIdRange};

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
    fn row_chunk(&self, ts: Timestamp, range: RowIdRange, max: usize) -> Result<RowsChunk>;

    /// Walks at most `max ≥ 1` keys of a non-empty `range` after `after` (exclusive) under one
    /// hold. With `slots` (a `Projection::Columns`' positions) a row needs to hold only those
    /// slots as [`nexdb_core::Row::slot`] reads them (the LSM table decodes them projected,
    /// Phase 21 item 7); other storages return whole rows.
    ///
    /// # Errors
    ///
    /// A storage read error; an LSM owner without a row (`SnapshotTooOld`,
    /// `StorageCorrupted`).
    fn key_chunk(
        &self,
        ts: Timestamp,
        range: &EncodedKeyRange,
        after: Option<&Key>,
        max: usize,
        slots: Option<&[usize]>,
    ) -> Result<KeysChunk>;

    /// The visible rows among `ids` (ascending, at most [`ChunkSource::batch`] of them) under
    /// one hold; absent ids are omitted.
    ///
    /// # Errors
    ///
    /// A storage read error.
    fn ids_chunk(&self, ts: Timestamp, ids: &[RowId]) -> Result<Vec<(RowId, Timestamp, Row)>>;

    /// Ids per hold in [`multi_get`] (`TestHooks::work_batch`).
    fn batch(&self) -> usize;
}

/// `Unsupported` for `max == 0` (a chunk of no items would claim the end of the table; code
/// review of Phase 13b item 8, M2).
pub(crate) fn check_chunk_max(max: usize) -> Result<()> {
    if max == 0 {
        return Err(Error::Unsupported {
            message: "a chunk of 0 items".to_owned(),
        });
    }
    Ok(())
}

/// Checks a read's arguments: projected column ids exist in the definition, the filter's type
/// matches its column (`TypeMismatch`); a filter needs `Projection::Columns`.
///
/// # Errors
///
/// `UnknownColumnName`, `TypeMismatch`, `Unsupported`.
pub(crate) fn check_read(projection: Projection<'_>, filter: Option<&ValueRange>) -> Result<()> {
    match projection {
        Projection::Rows => match filter {
            None => Ok(()),
            Some(_) => Err(Error::Unsupported {
                message: "a filtered read of whole rows (the filter needs a projection's \
                          definition)"
                    .to_owned(),
            }),
        },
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
pub(crate) fn column_positions(
    def: &TableDef,
    columns: &[nexdb_core::ColumnId],
    filter: Option<&ValueRange>,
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
    if let Some(f) = filter {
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
pub(crate) fn projected_slots(projection: Projection<'_>) -> Result<Option<Vec<usize>>> {
    match projection {
        Projection::Rows => Ok(None),
        Projection::Columns { def, columns } => column_positions(def, columns, None).map(Some),
    }
}

/// Puts rows into the shape of `projection`, keeping those that pass `filter` (only with
/// `Projection::Columns`, checked by [`check_read`]; NULL never matches).
pub(crate) fn shape(
    rows: Vec<(RowId, Timestamp, Row)>,
    projection: Projection<'_>,
    filter: Option<&ValueRange>,
) -> Fetched {
    match projection {
        Projection::Rows => Fetched::Rows(rows),
        Projection::Columns { def, columns } => {
            let mut out: Vec<Column> = columns
                .iter()
                .map(|c| Column::empty(def.columns[c.index()].data_type))
                .collect();
            let mut row_ids = Vec::with_capacity(rows.len());
            for (id, _, row) in &rows {
                if let Some(f) = filter
                    && !f.matches(row.slot(def, f.column))
                {
                    continue;
                }
                row_ids.push(*id);
                for (col, c) in out.iter_mut().zip(columns) {
                    col.push(row.slot(def, *c));
                }
            }
            Fetched::Columns(Batch {
                row_ids,
                columns: out,
            })
        }
    }
}

/// [`crate::table::TableReader::scan`] over `src`'s row chunks.
///
/// # Errors
///
/// As [`check_read`].
pub(crate) fn scan<'a, S: ChunkSource + ?Sized>(
    src: &'a S,
    ts: Timestamp,
    range: RowIdRange,
    projection: Projection<'a>,
    filter: Option<&'a ValueRange>,
) -> Result<Box<dyn ChunkedRead + 'a>> {
    check_read(projection, filter)?;
    Ok(Box::new(ScanCursor {
        src,
        ts,
        range,
        projection,
        filter,
        done: false,
    }))
}

struct ScanCursor<'a, S: ?Sized> {
    src: &'a S,
    ts: Timestamp,
    /// `after` advances with every chunk.
    range: RowIdRange,
    projection: Projection<'a>,
    filter: Option<&'a ValueRange>,
    done: bool,
}

impl<S: ChunkSource + ?Sized> ChunkedRead for ScanCursor<'_, S> {
    fn next_chunk(&mut self, max: usize) -> Result<ReadChunk> {
        check_chunk_max(max)?;
        if self.done {
            return Ok(ReadChunk {
                fetched: shape(Vec::new(), self.projection, None),
                examined_through: None,
                more: false,
            });
        }
        let chunk = self.src.row_chunk(self.ts, self.range, max)?;
        if chunk.last.is_some() {
            self.range.after = chunk.last;
        }
        self.done = !chunk.more;
        Ok(ReadChunk {
            fetched: shape(chunk.rows, self.projection, self.filter),
            examined_through: chunk.last,
            more: chunk.more,
        })
    }
}

/// [`crate::table::TableReader::key_range`] over `src`'s key chunks.
///
/// # Errors
///
/// As [`check_read`].
pub(crate) fn key_range<'a, S: ChunkSource + ?Sized>(
    src: &'a S,
    ts: Timestamp,
    range: &'a EncodedKeyRange,
    projection: Projection<'a>,
) -> Result<Box<dyn ChunkedRead + 'a>> {
    let slots = projected_slots(projection)?;
    Ok(Box::new(KeyCursor {
        src,
        ts,
        range,
        projection,
        slots,
        after: None,
        done: false,
    }))
}

struct KeyCursor<'a, S: ?Sized> {
    src: &'a S,
    ts: Timestamp,
    range: &'a EncodedKeyRange,
    projection: Projection<'a>,
    slots: Option<Vec<usize>>,
    after: Option<Key>,
    done: bool,
}

impl<S: ChunkSource + ?Sized> ChunkedRead for KeyCursor<'_, S> {
    fn next_chunk(&mut self, max: usize) -> Result<ReadChunk> {
        check_chunk_max(max)?;
        if self.done {
            return Ok(ReadChunk {
                fetched: shape(Vec::new(), self.projection, None),
                examined_through: None,
                more: false,
            });
        }
        let chunk = self.src.key_chunk(
            self.ts,
            self.range,
            self.after.as_ref(),
            max,
            self.slots.as_deref(),
        )?;
        self.done = chunk.resume.is_none();
        self.after = chunk.resume;
        Ok(ReadChunk {
            fetched: shape(chunk.rows, self.projection, None),
            examined_through: None,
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
pub(crate) fn multi_get<S: ChunkSource + ?Sized>(
    src: &S,
    ts: Timestamp,
    ids: &[RowId],
    projection: Projection<'_>,
) -> Result<Fetched> {
    // A real check (review of items 5–8b): one pass, cheaper than sorting.
    assert!(
        ids.windows(2).all(|w| w[0] < w[1]),
        "multi_get ids strictly ascending"
    );
    check_read(projection, None)?;
    let mut rows = Vec::new();
    for chunk in ids.chunks(src.batch().max(1)) {
        rows.extend(src.ids_chunk(ts, chunk)?);
    }
    Ok(shape(rows, projection, None))
}

/// Every row of a key range at `ts`, in key order (tests: the oracle reads).
///
/// # Errors
///
/// The first chunk's error.
#[cfg(test)]
pub(crate) fn collect_key_range(
    reader: &dyn crate::table::TableReader,
    ts: Timestamp,
    range: &EncodedKeyRange,
) -> Result<Vec<(RowId, Row)>> {
    let mut cursor = reader.key_range(ts, range, Projection::Rows)?;
    let mut rows = Vec::new();
    loop {
        let chunk = cursor.next_chunk(crate::locks::WORK_BOUND)?;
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
