//! Transaction blob staging and resolution helpers (split out of `txn/mod.rs`).

use std::sync::Arc;

use rizzdb_core::{ColumnId, Error, Result, Row, TableId, Value};

use super::Txn;

impl<'e> Txn<'e> {
    /// Externalizes non-PK values in `row` larger than `EngineConfig::inline_value_threshold`
    /// into transaction-staged `.blb` files (`ADR-0089`).
    pub(crate) fn staged_blob_bytes(&self) -> u64 {
        self.state
            .staged_blobs
            .as_ref()
            .map_or(0, crate::blobs::StagedBlobs::payload_bytes)
    }

    pub(crate) fn staged_blob_mark(&self) -> Option<crate::blobs::StagedBlobsMark> {
        self.state
            .staged_blobs
            .as_ref()
            .map(crate::blobs::StagedBlobs::mark)
    }

    pub(crate) fn rollback_staged_blobs(&mut self, mark: Option<crate::blobs::StagedBlobsMark>) {
        match mark {
            Some(m) => {
                if let Some(staged) = self.state.staged_blobs.as_mut() {
                    staged.rollback_to(m);
                }
            }
            None => {
                self.state.staged_blobs = None;
            }
        }
    }

    /// Fast-path wrapper around [`Self::externalize_row`] that avoids cloning `TableDef` when no
    /// inline `Text`/`Json`/`Bytes` value in `row` exceeds `inline_value_threshold` or
    /// `MAX_VALUE_BYTES`.
    #[inline]
    pub(crate) fn externalize_row_for(&mut self, t: TableId, row: Row) -> Result<(Row, Vec<u16>)> {
        let threshold = self.engine.config.inline_value_threshold;
        if !Self::row_exceeds_inline_or_max(&row, threshold) {
            return Ok((row, Vec::new()));
        }
        let def = self.def_of(t)?.clone();
        self.externalize_row(&def, row)
    }

    #[inline]
    fn row_exceeds_inline_or_max(row: &Row, threshold: usize) -> bool {
        let cap = threshold.min(rizzdb_core::MAX_VALUE_BYTES);
        for v in row.values() {
            let len = match v {
                Value::Text(s) => s.len(),
                Value::Json(j) => j.as_str().len(),
                Value::Bytes(b) => b.len(),
                _ => continue,
            };
            if len > cap {
                return true;
            }
        }
        false
    }

    pub(crate) fn externalize_row(
        &mut self,
        def: &rizzdb_core::TableDef,
        row: Row,
    ) -> Result<(Row, Vec<u16>)> {
        let threshold = self.engine.config.inline_value_threshold;
        if !Self::row_exceeds_inline_or_max(&row, threshold) {
            return Ok((row, Vec::new()));
        }
        crate::blobs::check_row_value_sizes(&row)?;
        let mut pending_blob_bytes = 0u64;
        for (i, v) in row.values().iter().enumerate() {
            let cid = ColumnId::new(u16::try_from(i).expect("columns fit u16"));
            if !def.is_key_column(cid)
                && !def.is_dropped(cid)
                && let Some((_, bytes)) = crate::blobs::blob_payload(v, threshold)
            {
                pending_blob_bytes = pending_blob_bytes.saturating_add(bytes.len() as u64);
            }
        }
        if pending_blob_bytes == 0 {
            return Ok((row, Vec::new()));
        }
        if let Some(cap) = self.engine.config.max_transaction_bytes {
            let projected = self
                .state
                .total_write_bytes
                .saturating_add(self.staged_blob_bytes())
                .saturating_add(pending_blob_bytes);
            if projected > cap {
                return Err(Error::TransactionTooLarge {
                    size: usize::try_from(projected).unwrap_or(usize::MAX),
                });
            }
        }
        let staged = self.state.staged_blobs.get_or_insert_with(|| {
            crate::blobs::StagedBlobs::new(
                self.engine.vfs.clone(),
                Arc::clone(self.engine.lsm_env.files.pool()),
            )
        });
        staged.externalize_row(def, row, threshold, &self.engine.checkpoint.manifest)
    }

    /// Finishes and fsyncs any transaction-staged `.blb` files outside `CommitSection`.
    pub(crate) fn finish_staged_blobs(&mut self) -> Result<()> {
        if let Some(staged) = self.state.staged_blobs.as_mut() {
            let _ = staged.finish_and_sync()?;
        }
        Ok(())
    }

    /// Resolves all out-of-row blobs in `row` before returning it across a public `Txn` boundary,
    /// reserving `sum(bref.len)` against the active statement's `ReadBudget` prior to VFS I/O.
    #[inline]
    pub(crate) fn resolve_row(&self, row: Row) -> Result<Row> {
        if !row.has_blobs() {
            return Ok(row);
        }
        let mut transient = rizzdb_core::ReadBudget::new(self.statement());
        crate::blobs::resolve_row_blobs_budgeted(
            row,
            self.engine.blob_reader.as_ref(),
            &mut transient,
        )
    }

    /// Resolves all out-of-row blobs in `row`, reserving `row_entry_bytes(&row) + sum(bref.len)`
    /// against `budget` prior to VFS I/O.
    #[inline]
    pub(crate) fn resolve_row_budgeted(
        &self,
        row: Row,
        budget: &mut rizzdb_core::ReadBudget,
    ) -> Result<Row> {
        crate::blobs::resolve_row_owned_budgeted(row, self.engine.blob_reader.as_ref(), budget)
    }

    /// Resolves all out-of-row blobs in `row`, reserving `sum(bref.len)` against `budget` prior
    /// to VFS I/O (for rows whose inline `row_entry_bytes` is already charged in `budget`).
    #[inline]
    pub(crate) fn resolve_row_blobs_budgeted(
        &self,
        row: Row,
        budget: &mut rizzdb_core::ReadBudget,
    ) -> Result<Row> {
        crate::blobs::resolve_row_blobs_budgeted(row, self.engine.blob_reader.as_ref(), budget)
    }

    /// Resolves slot `c` of `row` under `def` using the engine's shared blob reader, reserving
    /// `bref.len` against a transient statement `ReadBudget` prior to VFS I/O.
    #[inline]
    pub(crate) fn resolve_slot<'a>(
        &self,
        row: &'a Row,
        def: &'a rizzdb_core::TableDef,
        c: ColumnId,
    ) -> Result<std::borrow::Cow<'a, Value>> {
        if !row.has_blobs() {
            return Ok(std::borrow::Cow::Borrowed(row.slot(def, c)));
        }
        let mut transient = rizzdb_core::ReadBudget::new(self.statement());
        crate::blobs::resolve_slot_cow_budgeted(
            row,
            def,
            c,
            self.engine.blob_reader.as_ref(),
            &mut transient,
        )
    }

    /// Resolves slot `c` of `row` under `def`, charging `budget` prior to VFS I/O.
    #[inline]
    pub(crate) fn resolve_slot_budgeted<'a>(
        &self,
        row: &'a Row,
        def: &'a rizzdb_core::TableDef,
        c: ColumnId,
        budget: &mut rizzdb_core::ReadBudget,
    ) -> Result<std::borrow::Cow<'a, Value>> {
        crate::blobs::resolve_slot_cow_budgeted(
            row,
            def,
            c,
            self.engine.blob_reader.as_ref(),
            budget,
        )
    }

    /// Resolves only `slots` of `row` using a transient statement `ReadBudget` prior to VFS I/O.
    #[inline]
    pub(crate) fn resolve_row_slots<'a>(
        &self,
        row: &'a Row,
        slots: &[ColumnId],
    ) -> Result<std::borrow::Cow<'a, Row>> {
        if !row.has_blobs() {
            return Ok(std::borrow::Cow::Borrowed(row));
        }
        let mut transient = rizzdb_core::ReadBudget::new(self.statement());
        crate::blobs::resolve_row_slots_budgeted(
            row,
            slots,
            self.engine.blob_reader.as_ref(),
            &mut transient,
        )
    }
}
