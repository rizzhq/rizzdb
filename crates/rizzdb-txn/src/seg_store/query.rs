//! Shared MVCC query, snapshot-acquisition, own-write overlay, and batched dirty-recheck helpers
//! for [`SegmentedIndexStore`] families (`docs/internals/indexes-and-segments.md`, `ADR-0083`).

use rizzdb_core::FxMap;
use std::sync::Arc;

use rizzdb_core::{
    Batch, ColumnId, Error, IndexId, Result, RowId, SnapshotInterval, TableDef, TableId, Timestamp,
};
use rizzdb_index::pbitmap::Candidates;

use super::{SegmentFamily, SegmentedIndexStore};
use crate::table::{Projection, ReadCache};
use crate::txn::WriteOp;
use crate::{Engine, Txn};

impl Engine {
    /// Resolves a live segmented index by name at a fresh read-only snapshot and loads its current
    /// immutable snapshot.
    pub(crate) fn load_live_seg_snapshot<F: SegmentFamily>(
        &self,
        store: &SegmentedIndexStore<F>,
        kind_label: &str,
        index_name: &str,
    ) -> Result<Arc<F::Snapshot>> {
        let ro = self.begin_read_only();
        let parsed = rizzdb_core::ParsedObjectName::parse_sql_ident(index_name);
        let idx_id = ro
            .resolve_index(&parsed, &["public".to_owned()])
            .ok_or_else(|| Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!("unknown {kind_label} index {index_name:?}"),
            })?;
        let live = store
            .get(idx_id)
            .ok_or(Error::UnknownIndex { index: idx_id })?;
        live.load_snapshot()
            .ok_or(Error::UnknownIndex { index: idx_id })
    }
}

impl Txn<'_> {
    /// Loads a segmented index snapshot covering `self.snapshot.read_ts`, or returns `NotCovered`
    /// when the index is staged, dropped, missing, or does not cover `read_ts`.
    pub(crate) fn load_covered_seg_snapshot<F: SegmentFamily>(
        &self,
        store: &SegmentedIndexStore<F>,
        index: IndexId,
        table: TableId,
        staged_dropped: bool,
        covers: impl FnOnce(&F::Snapshot, Timestamp) -> bool,
        coverage: impl FnOnce(&F::Snapshot) -> Option<SnapshotInterval>,
    ) -> Result<Arc<F::Snapshot>> {
        let read_ts = self.snapshot.read_ts;
        let not_covered = |cov| Error::not_covered(table, read_ts, cov);
        if staged_dropped || self.is_staged_index(index) {
            return Err(not_covered(None));
        }
        let live = store.get(index).ok_or_else(|| not_covered(None))?;
        let snap = live.load_snapshot().ok_or_else(|| not_covered(None))?;
        if !covers(&snap, read_ts) {
            return Err(not_covered(coverage(&snap)));
        }
        Ok(snap)
    }

    /// Collects this transaction's uncommitted overlay entries for `table` into a 64-bit
    /// [`Candidates`] set plus a per-row mapped image, metering growth and checking cancellation.
    pub(crate) fn collect_own_overlay<V>(
        &self,
        table: TableId,
        budget: &mut rizzdb_core::ReadBudget,
        mut map_op: impl FnMut(&WriteOp, &mut rizzdb_core::ReadBudget) -> Result<Option<V>>,
    ) -> Result<(Candidates, FxMap<u64, Option<V>>)> {
        let mut bm = Candidates::new();
        let mut map = FxMap::new();
        let mut iter = self.state.overlay.table_iter(table)?;
        let mut seen = 0usize;
        while let Some((id, op)) = iter.next_entry()? {
            if (seen & 0xff) == 0 {
                self.check_cancel()?;
            }
            seen += 1;
            bm.insert(id.sequence);
            let mapped = map_op(op.as_ref(), budget)?;
            map.insert(id.sequence, mapped);
        }
        Ok((bm, map))
    }

    /// Streams committed row versions for `to_fetch` in bounded projected `multi_get` chunks at
    /// `self.snapshot.read_ts`, invoking `on_batch` per chunk and returning total rows fetched.
    pub(crate) fn for_each_recheck_batch(
        &self,
        table: TableId,
        table_def: &TableDef,
        cols: &[ColumnId],
        to_fetch: &Candidates,
        chunk_size: usize,
        mut on_batch: impl FnMut(Batch) -> Result<()>,
    ) -> Result<usize> {
        if to_fetch.is_empty() {
            return Ok(0);
        }
        let read_ts = self.snapshot.read_ts;
        let authority = self.reader_of(table);
        let est_rows = usize::try_from(to_fetch.len()).unwrap_or(usize::MAX);
        let cap = chunk_size.max(1).min(est_rows);
        let mut chunk = Vec::with_capacity(cap);
        let stmt = self.statement();
        let mut iter = to_fetch.iter();
        let mut rows_fetched = 0usize;
        loop {
            chunk.clear();
            for seq in iter.by_ref().take(chunk_size.max(1)) {
                chunk.push(RowId::new(seq));
            }
            if chunk.is_empty() {
                break;
            }
            self.check_cancel()?;
            let batch = authority
                .multi_get(
                    read_ts,
                    &chunk,
                    Projection::Columns {
                        def: table_def,
                        columns: cols,
                    },
                    ReadCache::Fill,
                    Some(&stmt),
                )?
                .into_batch()
                .ok_or_else(|| {
                    Error::storage_corrupted(
                        format!("table {table}"),
                        0,
                        "projected multi_get did not return column batch".to_owned(),
                    )
                })?;
            rows_fetched = rows_fetched.saturating_add(batch.row_ids.len());
            on_batch(batch)?;
        }
        Ok(rows_fetched)
    }
}
