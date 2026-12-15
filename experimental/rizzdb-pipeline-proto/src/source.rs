//! Where chunks come from: the engine's row cursor, or chunks held in memory.

use std::sync::atomic::{AtomicUsize, Ordering};

use rizzdb_core::{ColumnId, Result, TableId};

use crate::Chunk;

/// A stream of chunks for one consumer.
pub trait Source {
    /// The next chunk, `None` at the end.
    fn next_chunk(&mut self) -> Result<Option<Chunk>>;
}

/// The engine's column scan of a table (`Txn::table_columns`), the scan its plans use.
pub struct ScanSource<'r>(pub rizzdb_query::Batches<'r>);

impl Source for ScanSource<'_> {
    fn next_chunk(&mut self) -> Result<Option<Chunk>> {
        Ok(self.0.next().transpose()?.map(|b| {
            let len = b.len();
            Chunk::new(b.columns, len)
        }))
    }
}

/// Chunks in memory, handed out once each to any number of consumers (morsels).
pub struct MemSource<'a> {
    chunks: &'a [Chunk],
    next: AtomicUsize,
}

impl<'a> MemSource<'a> {
    /// A source over `chunks`.
    pub fn new(chunks: &'a [Chunk]) -> Self {
        Self {
            chunks,
            next: AtomicUsize::new(0),
        }
    }

    /// The next chunk not yet handed out.
    pub fn next_morsel(&self) -> Option<Chunk> {
        self.chunks
            .get(self.next.fetch_add(1, Ordering::Relaxed))
            .cloned()
    }
}

impl Source for &MemSource<'_> {
    fn next_chunk(&mut self) -> Result<Option<Chunk>> {
        Ok(self.next_morsel())
    }
}

impl<S: Source + ?Sized> Source for Box<S> {
    fn next_chunk(&mut self) -> Result<Option<Chunk>> {
        (**self).next_chunk()
    }
}

/// A table and the ids of its named columns.
pub fn resolve(
    txn: &rizzdb_txn::Txn<'_>,
    table: &str,
    columns: &[&str],
) -> Result<(TableId, Vec<ColumnId>)> {
    use rizzdb_query::Reader as _;
    let t = txn.table_id(table)?;
    let def = txn.table_def(t)?;
    let ids = columns
        .iter()
        .map(|name| {
            def.columns
                .iter()
                .position(|c| c.name == *name)
                .map(|i| ColumnId::new(i as u16))
                .unwrap_or_else(|| panic!("no column {name} in {table}"))
        })
        .collect();
    Ok((t, ids))
}

/// A scan of all rows of table `t`, projected to `columns`.
pub fn open_scan<'r>(
    txn: &'r rizzdb_txn::Txn<'r>,
    t: TableId,
    columns: &'r [ColumnId],
) -> Result<ScanSource<'r>> {
    Ok(ScanSource(rizzdb_query::Reader::table_columns(
        txn,
        t,
        columns,
        &[],
    )?))
}

/// All chunks of a source.
pub fn materialize(mut source: impl Source) -> Result<Vec<Chunk>> {
    let mut out = Vec::new();
    while let Some(chunk) = source.next_chunk()? {
        out.push(chunk);
    }
    Ok(out)
}
