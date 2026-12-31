//! Write-path ordered-index delta construction and uniqueness checks.

use rizzdb_core::{ColumnId, Error, Result, Row, RowId, TableId};
use rizzdb_index::ordered::{IndexWrite, OrderedIx};

use super::super::{Txn, WriteOp};
use crate::ordered::{ordered_of_table, secondary_ordered_of_table};
use crate::table::Table;

impl<'e> Txn<'e> {
    /// Table `t`'s secondary ordered indexes at the snapshot (excluding `primary_key_index`), as
    /// the write path encodes them (empty for a table without secondary ordered indexes).
    pub(crate) fn ordered_of(&self, t: TableId) -> Result<Vec<OrderedIx>> {
        let def = self.def_of(t)?;
        Ok(secondary_ordered_of_table(
            &self.catalog_view().catalog,
            self.effective_catalog_version(),
            def,
        ))
    }

    /// All ordered indexes of table `t` at the snapshot, including `primary_key_index`.
    pub(crate) fn all_ordered_of(&self, t: TableId) -> Result<Vec<OrderedIx>> {
        let def = self.def_of(t)?;
        Ok(ordered_of_table(
            &self.catalog_view().catalog,
            self.effective_catalog_version(),
            def,
        ))
    }

    /// The index check of a write of row `id` (ADR-0029 decisions 4–5; `None`: an
    /// insert) whose overlaid version is `current` (`committed`: it is the committed version
    /// the write supersedes) and whose after-image is `after` (`None`: a delete). Records the
    /// committed version's entries at the row's first touch; for each unique index whose
    /// non-NULL tuple `after` takes (a tuple `current` does not hold), probes the snapshot
    /// (skipping rows this transaction rewrote; review round 1, finding 5: a dropped index is
    /// not in the snapshot's list) and the own rows: `UniqueViolation` if either holds it.
    pub(super) fn index_check(
        &self,
        t: TableId,
        id: Option<RowId>,
        current: Option<&Row>,
        committed: bool,
        after: Option<&Row>,
        authority: &Table,
    ) -> Result<IndexWrite> {
        let ixs = self.ordered_of(t)?;
        self.index_check_with(t, id, current, committed, after, authority, &ixs)
    }

    /// Returns true when `owner`'s committed key for `ix` is still live in this transaction
    /// (either `owner` has no buffered write, or its buffered write is a `WriteOp::Patch` that
    /// left every column of `ix` untouched).
    pub(crate) fn committed_index_owner_unchanged(
        &self,
        t: TableId,
        owner: RowId,
        ix: &OrderedIx,
    ) -> Result<bool> {
        match self.get_write(t, owner)? {
            None => Ok(true),
            Some(WriteOp::Patch(_, changed, ..)) => {
                Ok(!ix.referenced_columns().iter().any(|c| changed.contains(c)))
            }
            Some(_) => Ok(false),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn index_check_with(
        &self,
        t: TableId,
        id: Option<RowId>,
        current: Option<&Row>,
        committed: bool,
        after: Option<&Row>,
        authority: &Table,
        ixs: &[OrderedIx],
    ) -> Result<IndexWrite> {
        if ixs.is_empty() {
            return Ok(IndexWrite::default());
        }
        let def = self.def_of(t)?;
        let ix_cols: Vec<ColumnId> = ixs
            .iter()
            .flat_map(|ix| ix.referenced_columns().iter().copied())
            .collect();
        let current_resolved = match current {
            // blob-budget: write-path index maintenance runs outside query ReadBudget
            Some(c) => Some(crate::blobs::resolve_row_slots(
                c,
                &ix_cols,
                self.engine.blob_reader.as_ref(),
            )?),
            None => None,
        };
        let current = current_resolved.as_deref();
        let after_resolved = match after {
            // blob-budget: write-path index maintenance runs outside query ReadBudget
            Some(a) => Some(crate::blobs::resolve_row_slots(
                a,
                &ix_cols,
                self.engine.blob_reader.as_ref(),
            )?),
            None => None,
        };
        let after = after_resolved.as_deref();
        let mut w = IndexWrite::default();
        if let (Some(id), Some(current)) = (id, current)
            && committed
        {
            let missing_old_ixs: Vec<OrderedIx> = ixs
                .iter()
                .filter(|ix| !self.state.indexes.has_old_for(t, id, ix.id))
                .cloned()
                .collect();
            if !missing_old_ixs.is_empty() {
                if !self.has_write(t, id)? {
                    w.old = Some(rizzdb_index::ordered::old_entries(
                        &missing_old_ixs,
                        def,
                        current,
                        id,
                    )?);
                } else if let Some(base_row) = authority.reader.get(self.snapshot.read_ts, id)? {
                    let conformed = def.conform(&base_row);
                    let missing_cols: Vec<ColumnId> = missing_old_ixs
                        .iter()
                        .flat_map(|ix| ix.referenced_columns().iter().copied())
                        .collect();
                    // blob-budget: write-path index maintenance runs outside query ReadBudget
                    let base_resolved = crate::blobs::resolve_row_slots(
                        &conformed,
                        &missing_cols,
                        self.engine.blob_reader.as_ref(),
                    )?;
                    w.old = Some(rizzdb_index::ordered::old_entries(
                        &missing_old_ixs,
                        def,
                        &base_resolved,
                        id,
                    )?);
                }
            }
        }
        let Some(after) = after else {
            return Ok(w);
        };
        for ix in ixs {
            ix.check_row_key_len(def, after)?;
        }
        for ix in ixs.iter().filter(|ix| ix.unique) {
            let Some((prefix, null)) = ix.eval_prefix(def, after)? else {
                continue;
            };
            if null {
                continue;
            }
            let held = match current {
                Some(c) => match ix.eval_prefix(def, c)? {
                    Some((cur_prefix, cur_null)) => !cur_null && cur_prefix == prefix,
                    None => false,
                },
                None => false,
            };
            if !held {
                // Only probe the shared table's ordered index when it is not a virtual staged
                // IndexId and its completion floor `since` is at or before our snapshot `read_ts`
                // (never probing a backfill stamped at T0 from S > read_ts). ADR-0030 decision 4
                // still rejects commits with `SchemaChanged` if `index_complete` flips while
                // `complete` was recorded false.
                let complete = !self.is_staged_index(ix.id)
                    && authority
                        .sink
                        .index_complete_since(ix.id)
                        .is_some_and(|since| self.snapshot.read_ts >= since);
                let probed = if complete {
                    // ADR-0030 decision 7: the probe of an index dropped since
                    // the snapshot is skipped (the drop's `index_version` refuses the commit).
                    match authority
                        .reader
                        .index_probe(self.snapshot.read_ts, ix.id, &prefix)
                    {
                        Err(Error::UnknownIndex { .. }) => None,
                        r => r?,
                    }
                } else {
                    None
                };
                let committed_owner = match probed
                    .or_else(|| self.staged_unique_owner(ix.id, &prefix))
                    .filter(|owner| Some(*owner) != id)
                {
                    Some(owner) if self.committed_index_owner_unchanged(t, owner, ix)? => {
                        Some(owner)
                    }
                    _ => None,
                };
                let own = self.state.indexes.own_holder(t, ix.id, &prefix, id);
                if committed_owner.is_some() || own.is_some() {
                    return Err(Error::UniqueViolation {
                        table: t,
                        index: ix.id,
                    });
                }
                w.probes.push((ix.id, complete));
            } else if let Some(flag) = id.and_then(|id| self.state.indexes.probe_flag(t, id, ix.id))
            {
                // An own row keeping its tuple keeps the probe that took it.
                w.probes.push((ix.id, flag));
            }
            w.tuples.push((ix.id, prefix));
        }
        Ok(w)
    }
}
