//! `SelectPlan` execution entrypoints, row locking, explain, count, and extremes.

use super::*;

impl SelectPlan {
    pub(crate) fn calls(&self, names: &[&str]) -> bool {
        let count_calls = |c: &Count| matches!(c, Count::Expr(e) if calls_expr(e, names));
        self.outputs
            .iter()
            .chain(self.filter.iter())
            .any(|e| calls_expr(e, names))
            || self.limit.as_ref().is_some_and(count_calls)
            || count_calls(&self.offset)
            || match &self.source {
                Source::Aggregate(a) => a.calls(names),
                Source::Window(w) => w.calls(names),
                Source::ProjectSet(p) => p.calls(names),
                Source::Join(j) => j.calls(names),
                Source::Derived(d) => d.calls(names),
                Source::Union(u) => u.arms.iter().any(|p| p.calls(names)),
                _ => false,
            }
    }

    /// Numbers the table scans with parameter ranges from `next` on ([`Env::scans`]).
    pub(crate) fn number_scans(&mut self, next: &mut usize) {
        match &mut self.source {
            Source::Table(t) => {
                // A scan with parameter ranges or `LIKE` tests builds its filters per execution:
                // the ranges take the parameters' values, the tests the statement (ADR-0080).
                if !t.params.is_empty() || !t.scan.text.is_empty() {
                    t.scan_number = Some(*next);
                    *next += 1;
                }
            }
            Source::OneRow => {}
            Source::Aggregate(a) => a.number_scans(next),
            Source::Window(w) => w.number_scans(next),
            Source::ProjectSet(p) => p.number_scans(next),
            Source::Join(j) => j.number_scans(next),
            Source::Derived(d) => d.number_scans(next),
            Source::Union(u) => u.arms.iter_mut().for_each(|p| p.number_scans(next)),
        }
    }

    pub(crate) fn limit_without_order(&self) -> bool {
        self.sort.is_empty() && (self.limit.is_some() || !matches!(self.offset, Count::Const(0)))
    }

    pub(crate) fn tables(&self) -> Box<dyn Iterator<Item = TableId> + '_> {
        match &self.source {
            Source::Table(t) => Box::new(std::iter::once(t.table)),
            Source::OneRow => Box::new(std::iter::empty()),
            Source::Aggregate(a) => Box::new(a.tables()),
            Source::Window(w) => Box::new(w.tables()),
            Source::ProjectSet(p) => Box::new(p.tables()),
            Source::Join(j) => Box::new(j.tables()),
            Source::Derived(d) => d.tables(),
            Source::Union(u) => {
                Box::new(u.arms.iter().flat_map(crate::subquery::Statement::tables))
            }
        }
    }

    /// The output batches, pulled one at a time.
    pub(crate) fn run<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        if !self.locking.is_empty() {
            return self.run_locking(env, storage);
        }
        if let (Some(p), Source::Table(t)) = (&self.point, &self.source)
            && let Some(keys) = p.points.values(p.dt, &env)?
        {
            env.rc.check_cancel()?;
            let types = &self.types[..self.visible];
            match keys.as_slice() {
                [] => return Ok(Box::new(std::iter::empty())),
                [key] => {
                    let out = match storage.pk_point(t.table, key, &p.read)? {
                        Some(row) => Some(p.emit_row(&row, types)?),
                        None => None,
                    };
                    return Ok(Box::new(out.map(Ok).into_iter()));
                }
                _ => {
                    // Deduplicate keys across chunks so streaming bounded batches never emit
                    // duplicate rows when the same key appears in multiple chunks (`ADR-0080`).
                    let mut seen = rizzdb_core::FoldSet::with_capacity_and_seed(
                        keys.len().min(4096),
                        env.rc.hash_seed(),
                    );
                    let mut unique = rizzdb_core::TrackedVec::try_with_capacity_query(
                        keys.len().min(4096),
                        env.rc.tracked_resources(),
                    )?;
                    for k in keys {
                        if seen.insert(SqlSetKey(k.clone())) {
                            unique.try_push(k)?;
                        }
                    }
                    let chunker = crate::spill::AdaptiveChunker::new(
                        16,
                        256,
                        crate::spill::OUT_BATCH_BYTES,
                        env.rc,
                    );
                    return Ok(Box::new(PkPointsIter {
                        table: t.table,
                        point: p,
                        types,
                        storage,
                        rc: env.rc,
                        keys: unique,
                        pos: 0,
                        chunker,
                        failed: false,
                    }));
                }
            }
        }
        let offset = self.count(&self.offset, &env, "OFFSET")?.unwrap_or(0);
        let limit = match &self.limit {
            Some(c) => self.count(c, &env, "LIMIT")?,
            None => None,
        };
        if limit == Some(0) {
            return Ok(Box::new(std::iter::empty()));
        }
        let has_distinct_on = !self.distinct_on.is_empty();
        let keep = limit.map(|n| n.saturating_add(offset));
        let pushdown_keep = if has_distinct_on || self.fetch_with_ties {
            None
        } else {
            keep
        };
        if let Some(k) = pushdown_keep
            && let Some(rows) = self.try_run_late_top_n(env.clone(), storage, offset, k, limit)?
        {
            return Ok(rows);
        }
        let rows = self.filtered(env, storage, pushdown_keep, None)?;
        if self.fetch_with_ties && !self.sort.is_empty() {
            let sort_keep = (limit == Some(0)).then_some(0);
            let tied = WithTiesIter::new(rows, self, sort_keep, offset, limit, storage)?;
            return Ok(Box::new(Emit {
                rows: Box::new(tied),
                skip: 0,
                left: None,
                types: &self.types[..self.visible],
            }));
        }
        let rows: Box<dyn Iterator<Item = Result<ResultBatch>> + 'a> = if has_distinct_on {
            let sort_keep = (limit == Some(0)).then_some(0);
            Box::new(UniqueOnIter::new(rows, self, sort_keep, storage)?)
        } else if self.sort.is_empty() {
            Box::new(rows)
        } else {
            Box::new(Sorted::new(rows, self, keep, storage)?)
        };
        Ok(Box::new(Emit {
            rows,
            skip: offset,
            left: limit,
            types: &self.types[..self.visible],
        }))
    }

    /// Executes a `SELECT ... FOR UPDATE | FOR SHARE` statement (`ADR-0082`).
    ///
    /// Rejects read-only transactions immediately (`25006`), locks every surviving row after
    /// filtering (and after sorting when `ORDER BY` is present), skips `SKIP LOCKED` rows before
    /// counting `OFFSET`/`LIMIT`, and stops once `LIMIT` locked rows are collected.
    pub(super) fn run_locking<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        if storage.is_read_only() {
            return Err(Error::ReadOnlyTransaction);
        }
        if !self.distinct_on.is_empty() {
            return Err(Error::Unsupported {
                message: "FOR UPDATE/SHARE is not allowed with DISTINCT clause".into(),
            });
        }
        if self.fetch_with_ties
            && self
                .locking
                .iter()
                .any(|l| l.wait == rizzdb_core::LockWait::SkipLocked)
        {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "SKIP LOCKED and WITH TIES options cannot be used together".into(),
            });
        }
        let offset = self.count(&self.offset, &env, "OFFSET")?.unwrap_or(0);
        let limit = match &self.limit {
            Some(c) => self.count(c, &env, "LIMIT")?,
            None => None,
        };
        let Source::Table(t) = &self.source else {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "FOR UPDATE/SHARE is currently supported on base-table SELECT queries"
                    .into(),
            });
        };
        if limit == Some(0) {
            return Ok(Box::new(std::iter::empty()));
        }
        let lock = self
            .locking
            .iter()
            .find(|l| l.table == t.table)
            .copied()
            .unwrap_or(self.locking[0]);

        let (input, exact) = self.open(&env, storage, None, None)?;
        let Input::Table(batches) = input else {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "FOR UPDATE/SHARE is currently supported on base-table SELECT queries"
                    .into(),
            });
        };
        let compiled = self.compiled_for(&env, exact)?;
        let visible_types = &self.types[..self.visible];

        if !self.sort.is_empty() {
            let mut sorter = crate::spill::RunSorter::new(self.sort.clone(), env.rc, storage);
            let mut max_batch_bytes = 0usize;
            for batch in batches {
                env.rc.check_cancel()?;
                let Batch { row_ids, columns } = batch?;
                if row_ids.is_empty() {
                    continue;
                }
                let input_rb = if columns.is_empty() {
                    nulls(row_ids.len())
                } else {
                    ResultBatch::new(columns)
                };
                max_batch_bytes =
                    max_batch_bytes.max(columns_bytes(input_rb.columns(), input_rb.len()));
                let (filtered_rb, filtered_ids) = match compiled.filter.as_deref() {
                    Some(f) => match crate::vector::filter_selection(&input_rb, f, &env)? {
                        None => (input_rb, row_ids),
                        Some(sel) if sel.is_empty() => continue,
                        Some(sel) => (
                            ResultBatch::new(
                                input_rb.columns().iter().map(|c| c.gather(&sel)).collect(),
                            ),
                            sel.iter().map(|&i| row_ids[i]).collect(),
                        ),
                    },
                    None => (input_rb, row_ids),
                };
                if env.rc.metered() && filtered_rb.len() > 1 && compiled_may_amplify(&compiled) {
                    let mut pending = PendingProjection::new(filtered_rb, &compiled);
                    let mut id_offset = 0usize;
                    while let Some(proj) = pending.next_chunk(&compiled, &env)? {
                        let chunk_len = proj.len();
                        max_batch_bytes =
                            max_batch_bytes.max(columns_bytes(proj.columns(), chunk_len));
                        for i in 0..chunk_len {
                            let row_id = filtered_ids[id_offset + i];
                            let mut row: Vec<Value> =
                                proj.columns().iter().map(|c| c.get(i)).collect();
                            row.push(Value::Int64(row_id.sequence as i64));
                            sorter.push(row)?;
                        }
                        id_offset += chunk_len;
                        drop(proj);
                        sorter.ensure_headroom(crate::spill::sort_upstream_headroom(
                            max_batch_bytes,
                            env.rc,
                        ))?;
                    }
                } else {
                    let proj = project(&compiled, filtered_rb, &env)?;
                    for (i, &row_id) in filtered_ids.iter().enumerate() {
                        let mut row: Vec<Value> = proj.columns().iter().map(|c| c.get(i)).collect();
                        // Append the RowId sequence as the trailing slot (outside `self.sort` and
                        // `self.visible`) so external merge sort carries it without changing sort keys.
                        row.push(Value::Int64(row_id.sequence as i64));
                        sorter.push(row)?;
                    }
                    sorter.ensure_headroom(crate::spill::sort_upstream_headroom(
                        max_batch_bytes,
                        env.rc,
                    ))?;
                }
            }
            let sorted = sorter.finish()?;
            let mut held = Reservation::new(env.rc);
            let mut boundary_held = Reservation::new(env.rc);
            let mut boundary_key: Option<Vec<Value>> = None;
            let mut cols: Vec<Column> = visible_types
                .iter()
                .map(|dt| Column::with_capacity(*dt, OUT_BATCH_ROWS))
                .collect();
            let mut skipped_offset = 0usize;
            let mut emitted = 0usize;
            for item in sorted {
                if limit == Some(0) {
                    break;
                }
                if !self.fetch_with_ties && limit.is_some_and(|l| emitted >= l) {
                    break;
                }
                let mut row = item?;
                let seq = match row.pop() {
                    Some(Value::Int64(v)) => v as u64,
                    _ => unreachable!("RowId sequence appended above"),
                };
                if self.fetch_with_ties
                    && limit.is_some_and(|l| emitted >= l)
                    && !boundary_key.as_deref().is_some_and(|bkey| {
                        sort_keys_equal(&row, bkey, &self.sort, env.rc.time_zone())
                    })
                {
                    break;
                }
                let row_id = RowId::new(seq);
                env.rc.check_cancel()?;
                match storage.lock_row(lock.table, row_id, lock.mode, lock.wait)? {
                    rizzdb_core::LockOutcome::Skipped => continue,
                    rizzdb_core::LockOutcome::Acquired => {
                        if skipped_offset < offset {
                            skipped_offset += 1;
                            continue;
                        }
                        if env.rc.metered() {
                            let row_b: usize = row
                                .iter()
                                .take(self.visible)
                                .map(rizzdb_core::query_memory::value_bytes)
                                .sum();
                            held.grow(row_b.max(8))?;
                        }
                        for ((c, dt), v) in cols
                            .iter_mut()
                            .zip(visible_types)
                            .zip(row.iter().take(self.visible))
                        {
                            let coerced = if *v == Value::Null || dt.admits(v) {
                                std::borrow::Cow::Borrowed(v)
                            } else {
                                std::borrow::Cow::Owned(
                                    rizzdb_core::CastRegistry::cast_scalar_with_enums(
                                        v.clone(),
                                        *dt,
                                        env.rc.time_zone(),
                                        Some(&|id| env.rc.enum_def(id)),
                                    )?,
                                )
                            };
                            c.try_push(&coerced).map_err(|e| Error::InvalidQuery {
                                kind: rizzdb_core::QueryErrorKind::Syntax,
                                message: e.to_string(),
                            })?;
                        }
                        emitted += 1;
                        if self.fetch_with_ties && limit.is_some_and(|l| emitted == l) {
                            boundary_key =
                                Some(capture_sort_key(&row, &self.sort, &mut boundary_held)?);
                        }
                    }
                }
            }
            let out: Vec<ResultBatch> = if emitted == 0 {
                Vec::new()
            } else {
                vec![ResultBatch::new(cols)]
            };
            return Ok(Box::new(HeldLockingBatches {
                rows: out.into_iter(),
                _held: held,
            }));
        }

        // Unsorted streaming locking scan: filter each batch, lock rows in scan order, apply
        // SKIP LOCKED / OFFSET / LIMIT, and emit projected visible columns.
        let mut out_batches: Vec<ResultBatch> = Vec::new();
        let mut held = Reservation::new(env.rc);
        let mut skipped_offset = 0usize;
        let mut emitted = 0usize;
        'batches: for batch in batches {
            env.rc.check_cancel()?;
            let Batch { row_ids, columns } = batch?;
            if row_ids.is_empty() {
                continue;
            }
            let input_rb = if columns.is_empty() {
                nulls(row_ids.len())
            } else {
                ResultBatch::new(columns)
            };
            let (filtered_rb, filtered_ids) = match compiled.filter.as_deref() {
                Some(f) => match crate::vector::filter_selection(&input_rb, f, &env)? {
                    None => (input_rb, row_ids),
                    Some(sel) if sel.is_empty() => continue,
                    Some(sel) => (
                        ResultBatch::new(
                            input_rb.columns().iter().map(|c| c.gather(&sel)).collect(),
                        ),
                        sel.iter().map(|&i| row_ids[i]).collect(),
                    ),
                },
                None => (input_rb, row_ids),
            };
            let mut keep_idx: Vec<usize> = Vec::with_capacity(filtered_ids.len());
            for (i, &row_id) in filtered_ids.iter().enumerate() {
                if limit.is_some_and(|l| emitted >= l) {
                    break;
                }
                env.rc.check_cancel()?;
                match storage.lock_row(lock.table, row_id, lock.mode, lock.wait)? {
                    rizzdb_core::LockOutcome::Skipped => continue,
                    rizzdb_core::LockOutcome::Acquired => {
                        if skipped_offset < offset {
                            skipped_offset += 1;
                            continue;
                        }
                        keep_idx.push(i);
                        emitted += 1;
                    }
                }
            }
            if !keep_idx.is_empty() {
                let kept = ResultBatch::new(
                    filtered_rb
                        .columns()
                        .iter()
                        .map(|c| c.gather(&keep_idx))
                        .collect(),
                );
                let proj = project(&compiled, kept, &env)?;
                let mut cols: Vec<Column> = Vec::with_capacity(visible_types.len());
                for (c, &dt) in proj.into_columns().into_iter().zip(visible_types) {
                    cols.push(declared(c, dt)?);
                }
                let rb = ResultBatch::new(cols);
                held.grow(columns_bytes(rb.columns(), rb.len()))?;
                out_batches.push(rb);
            }
            if limit.is_some_and(|l| emitted >= l) {
                break 'batches;
            }
        }
        Ok(Box::new(HeldLockingBatches {
            rows: out_batches.into_iter(),
            _held: held,
        }))
    }

    /// The filtered and projected rows of the source, before sort, offset and limit (in the
    /// types the expressions give); `keep` is how many rows the limit and offset take.
    pub(super) fn filtered<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
        keep: Option<usize>,
        keys: Option<(usize, Vec<Value>)>,
    ) -> Result<Rows<'a>> {
        let (input, exact) = self.open(&env, storage, keep, keys)?;
        let compiled = self.compiled_for(&env, exact)?;
        let rc = env.rc;
        Ok(Rows {
            visible: self.visible,
            distinct: self.distinct,
            compiled,
            env,
            storage,
            input,
            pending_proj: None,
            seen: FoldSet::with_seed(rc.hash_seed()),
            held: Reservation::new(rc),
            max_batch_bytes: 0,
            spilled: None,
        })
    }

    /// The compiled filter and outputs of a run with `env`'s parameters, the filter dropped
    /// when the read answers it (`exact`).
    pub(super) fn compiled_for(&self, env: &Env<'_>, exact: bool) -> Result<Arc<Compiled>> {
        let filter = self.filter.is_some() && !exact;
        Ok(
            if self.with_params.contains(&true) || (self.filter.is_some() && exact) {
                Arc::new(self.bind(&env.params, filter)?)
            } else {
                Arc::clone(&self.compiled)
            },
        )
    }

    /// The output rows of a plan that reads one table's stored rows and keeps or drops each
    /// (no sort, `DISTINCT`, offset, limit or full-text calls), with the row id of each: the
    /// target rows of a write. `None` for any other plan.
    pub(crate) fn rows_with_ids<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
        held: &mut Reservation<'_>,
    ) -> Option<Result<(Vec<ResultBatch>, Vec<RowId>)>> {
        let t = match &self.source {
            Source::Table(t) if t.fts.is_none() => t,
            _ => return None,
        };
        if let Some(p) = &self.point {
            return Some((|| {
                let Some(keys) = p.points.values(p.dt, &env)? else {
                    return self.ids_of_table(env, storage, held);
                };
                env.rc.check_cancel()?;
                let batch = storage.pk_points(t.table, &keys, &p.read)?;
                let ids = batch.row_ids.clone();
                let out: Vec<ResultBatch> = p
                    .emit(batch, &self.types[..self.visible])?
                    .into_iter()
                    .collect();
                for b in &out {
                    held.grow(columns_bytes(b.columns(), b.len()))?;
                }
                Ok((out, ids))
            })());
        }
        if self.distinct
            || !self.distinct_on.is_empty()
            || !self.sort.is_empty()
            || !matches!(self.offset, Count::Const(0))
            || self.limit.is_some()
        {
            return None;
        }
        Some(self.ids_of_table(env, storage, held))
    }

    /// Streams matching `RowId`s of a single-table scan/filter directly to `sink` without
    /// buffering rows in memory (`ADR-0081`, used by bulk `UPDATE`).
    pub(crate) fn for_each_id<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
        mut sink: impl FnMut(&[RowId]) -> Result<()>,
    ) -> Option<Result<()>> {
        let t = match &self.source {
            Source::Table(t) if t.fts.is_none() => t,
            _ => return None,
        };
        if self.distinct
            || !self.distinct_on.is_empty()
            || !self.sort.is_empty()
            || !matches!(self.offset, Count::Const(0))
            || self.limit.is_some()
        {
            return None;
        }
        if let Some(p) = &self.point {
            return Some((|| {
                let Some(keys) = p.points.values(p.dt, &env)? else {
                    return self.stream_table_ids(env, storage, &mut sink);
                };
                env.rc.check_cancel()?;
                let batch = storage.pk_points(t.table, &keys, &p.read)?;
                if !batch.row_ids.is_empty() {
                    sink(&batch.row_ids)?;
                }
                Ok(())
            })());
        }
        Some(self.stream_table_ids(env, storage, &mut sink))
    }

    pub(super) fn stream_table_ids<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
        sink: &mut impl FnMut(&[RowId]) -> Result<()>,
    ) -> Result<()> {
        let (input, exact) = self.open(&env, storage, None, None)?;
        let Input::Table(batches) = input else {
            unreachable!("a table source opens its stored rows");
        };
        let compiled = self.compiled_for(&env, exact)?;
        for batch in batches {
            env.rc.check_cancel()?;
            let Batch { row_ids, columns } = batch?;
            if row_ids.is_empty() {
                continue;
            }
            let input = if columns.is_empty() {
                nulls(row_ids.len())
            } else {
                ResultBatch::new(columns)
            };
            let kept = match compiled.filter.as_deref() {
                Some(f) => match crate::vector::filter_selection(&input, f, &env)? {
                    None => row_ids,
                    Some(sel) if sel.is_empty() => continue,
                    Some(sel) => sel.iter().map(|&i| row_ids[i]).collect(),
                },
                None => row_ids,
            };
            if !kept.is_empty() {
                sink(&kept)?;
            }
        }
        Ok(())
    }

    /// The filtered, projected rows of a table source with the row id of each, their bytes
    /// reserved in `held` as each batch is kept.
    pub(super) fn ids_of_table<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
        held: &mut Reservation<'_>,
    ) -> Result<(Vec<ResultBatch>, Vec<RowId>)> {
        (|| {
            let (input, exact) = self.open(&env, storage, None, None)?;
            let Input::Table(batches) = input else {
                unreachable!("a table source opens its stored rows");
            };
            let compiled = self.compiled_for(&env, exact)?;
            let mut out = Vec::new();
            let mut ids = Vec::new();
            for batch in batches {
                env.rc.check_cancel()?;
                let Batch { row_ids, columns } = batch?;
                if row_ids.is_empty() {
                    continue;
                }
                let input = if columns.is_empty() {
                    nulls(row_ids.len())
                } else {
                    ResultBatch::new(columns)
                };
                let (input, kept) = match compiled.filter.as_deref() {
                    Some(f) => match crate::vector::filter_selection(&input, f, &env)? {
                        None => (input, row_ids),
                        Some(sel) if sel.is_empty() => continue,
                        Some(sel) => (
                            ResultBatch::new(
                                input.columns().iter().map(|c| c.gather(&sel)).collect(),
                            ),
                            sel.iter().map(|&i| row_ids[i]).collect(),
                        ),
                    },
                    None => (input, row_ids),
                };
                let b = project(&compiled, input, &env)?;
                held.grow(columns_bytes(b.columns(), b.len()))?;
                out.push(b);
                ids.extend(kept);
            }
            Ok((out, ids))
        })()
    }

    /// Every row of a plan without sort, offset or limit, in the types its expressions give.
    pub(crate) fn rows<'a>(&'a self, env: Env<'a>, storage: &'a dyn Storage) -> Result<Rows<'a>> {
        self.filtered(env, storage, None, None)
    }

    /// [`SelectPlan::rows`] of a table plan read by the values `keys` of table slot `slot`:
    /// at least every row whose `slot` is among them (a read the keys do not narrow hands out
    /// the others too).
    pub(crate) fn rows_keyed<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
        slot: usize,
        keys: Vec<Value>,
    ) -> Result<Rows<'a>> {
        self.filtered(env, storage, None, Some((slot, keys)))
    }

    /// The output of the plan with its limit `limit` (its own offset none).
    pub(crate) fn run_limited<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
        limit: usize,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let has_distinct_on = !self.distinct_on.is_empty();
        let pushdown_keep = if has_distinct_on { None } else { Some(limit) };
        let rows = self.filtered(env, storage, pushdown_keep, None)?;
        let rows: Box<dyn Iterator<Item = Result<ResultBatch>> + 'a> = if has_distinct_on {
            let sort_keep = (limit == 0).then_some(0);
            Box::new(UniqueOnIter::new(rows, self, sort_keep, storage)?)
        } else if self.sort.is_empty() {
            Box::new(rows)
        } else {
            Box::new(Sorted::new(rows, self, Some(limit), storage)?)
        };
        Ok(Box::new(Emit {
            rows,
            skip: 0,
            left: Some(limit),
            types: &self.types[..self.visible],
        }))
    }

    /// The compiled expressions with `params` bound: those holding a parameter compiled again,
    /// the others shared; without the filter unless `filter`.
    pub(super) fn bind(&self, params: &[Value], filter: bool) -> Result<Compiled> {
        let compile = |e: &TypedExpr| -> Result<Arc<CompiledExpr>> {
            let mut e = e.clone();
            bind_params(&mut e, Some(params))?;
            compile_typed_expr(&e)
                .map(Arc::new)
                .ok_or_else(|| Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: "expression outside the evaluator".into(),
                })
        };
        let filter = match (&self.filter, &self.compiled.filter) {
            _ if !filter => None,
            (Some(f), _) if self.with_params[0] => {
                let mut e = f.clone();
                bind_params(&mut e, Some(params))?;
                Some(Arc::new(
                    crate::vector::compile_typed_filter(&e).ok_or_else(|| Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: "expression outside the evaluator".into(),
                    })?,
                ))
            }
            (_, c) => c.clone(),
        };
        let mut outputs = Vec::with_capacity(self.outputs.len());
        for ((e, c), p) in self
            .outputs
            .iter()
            .zip(&self.compiled.outputs)
            .zip(&self.with_params[1..])
        {
            outputs.push(if *p { compile(e)? } else { Arc::clone(c) });
        }
        Ok(Compiled { filter, outputs })
    }

    /// Pushes the `EXPLAIN` lines of the plan run with `env`'s parameters to `out`
    /// (docs/internals/query-execution.md); `names` names its visible outputs, when the statement gives them.
    pub(crate) fn explain(
        &self,
        env: &Env<'_>,
        storage: &dyn Storage,
        names: Option<&[String]>,
        out: &mut crate::explain::Lines,
    ) -> Result<()> {
        let slot_name = |i: usize| self.slot_name(i);
        let output = |i: usize| match names.and_then(|n| n.get(i)) {
            Some(n) => n.clone(),
            None => crate::explain::expr(&self.outputs[i], &slot_name),
        };
        let offset = self.count(&self.offset, env, "OFFSET")?.unwrap_or(0);
        let limit = match &self.limit {
            Some(c) => self.count(c, env, "LIMIT")?,
            None => None,
        };
        if let Some(n) = limit {
            if self.fetch_with_ties {
                out.push(format!("Limit {n} with ties"));
            } else {
                out.push(format!("Limit {n}"));
            }
        }
        if offset > 0 {
            out.push(format!("Offset {offset}"));
        }
        if !self.distinct_on.is_empty() {
            let keys: Vec<String> = self.distinct_on.iter().map(|&i| output(i)).collect();
            out.push(format!("UniqueOn [{}]", keys.join(", ")));
        }
        if !self.sort.is_empty() {
            let keys: Vec<String> = self
                .sort
                .iter()
                .map(|(i, o)| format!("{} {}", output(*i), o.label()))
                .collect();
            out.push(format!("Sort [{}]", keys.join(", ")));
        }
        if self.distinct {
            out.push("Distinct");
        }
        if let Source::Aggregate(a) = &self.source
            && self.filter.is_none()
        {
            return a.explain(env, storage, out);
        }
        let cols: Vec<String> = (0..self.visible).map(output).collect();
        out.push(format!("Project [{}]", cols.join(", ")));
        let explain_keep = if self.distinct_on.is_empty() && !self.fetch_with_ties {
            limit.map(|n| n.saturating_add(offset))
        } else {
            None
        };
        self.explain_input(env, storage, explain_keep, out)
    }

    /// How many outputs the plan computes.
    pub(crate) fn output_count(&self) -> usize {
        self.outputs.len()
    }

    /// Output `i` as `EXPLAIN` prints it.
    pub(crate) fn output_text(&self, i: usize) -> String {
        crate::explain::expr(&self.outputs[i], &|s| self.slot_name(s))
    }

    /// Pushes the `EXPLAIN` lines of the plan's filter and source to `out`; `keep` is how
    /// many rows the limit and offset take.
    pub(crate) fn explain_input(
        &self,
        env: &Env<'_>,
        storage: &dyn Storage,
        keep: Option<usize>,
        out: &mut crate::explain::Lines,
    ) -> Result<()> {
        let slot_name = |i: usize| self.slot_name(i);
        let filter = |out: &mut crate::explain::Lines| {
            if let Some(f) = &self.filter {
                out.push(format!("Filter {}", crate::explain::expr(f, &slot_name)));
            }
        };
        let t = match &self.source {
            Source::OneRow => return Ok(()),
            Source::Table(t) => t,
            Source::Aggregate(a) => {
                filter(out);
                return out.nest(|out| a.explain(env, storage, out));
            }
            Source::Window(w) => {
                filter(out);
                return out.nest(|out| w.explain(env, storage, out));
            }
            Source::ProjectSet(p) => {
                filter(out);
                return out.nest(|out| p.explain(env, storage, out));
            }
            Source::Join(j) => {
                filter(out);
                return out.nest(|out| j.explain(env, storage, out));
            }
            Source::Derived(d) => {
                filter(out);
                return out.nest(|out| d.explain(env, storage, None, out));
            }
            Source::Union(u) => {
                filter(out);
                if u.ops.iter().all(|(op, _)| *op == rizzdb_sql::SetOp::Union) {
                    let all = if u.distinct_arms == 0 { " all" } else { "" };
                    out.push(format!("Union{all} arms={}", u.arms.len()));
                } else {
                    out.push(format!("SetOp arms={}", u.arms.len()));
                }
                return out.nest(|out| {
                    u.arms
                        .iter()
                        .try_for_each(|arm| arm.explain(env, storage, None, out))
                });
            }
        };
        let point = match &self.point {
            Some(p) => p.points.values(p.dt, env)?,
            None => None,
        };
        let (read, exact) = match point {
            Some(keys) => (Read::Points(keys), true),
            None => {
                let target = t.target(t.projected_cols(), t.fts.is_none() && self.filter.is_some());
                choose(&t.facts, &target, keep, env, storage)?
            }
        };
        let full = matches!(read, Read::Full);
        let exact = exact || (full && t.scan_answers(env, storage));
        if !exact {
            filter(out);
        }
        let mut line = crate::explain::read(&read, &t.def, &storage.indexes_of(t.table));
        if full
            && (!t.scan.ranges.is_empty()
                || !t.scan.text.is_empty()
                || !t.scan.json.is_empty()
                || !t.scan.projs.is_empty())
        {
            line.push_str(&crate::explain::pushdown(&t.scan, &t.def));
        }
        match &t.fts {
            Some(f) => {
                out.push(f.line(&t.def.name.display_sql(), self.sort.len().saturating_sub(1)));
                if f.wheres.is_empty() {
                    out.nest(|out| out.push(line));
                } else if f.top_k.is_none()
                    && !f.non_fts_filter_has_fts
                    && let Ok(Some(cands)) =
                        fts::resolve_where_candidates(f, t.table, &t.def, env, storage)
                {
                    let target = t.target(t.projected_cols(), true);
                    if let Ok((fts_read, _)) = choose_with_base(
                        &f.non_fts_facts,
                        &target,
                        keep,
                        Some(&cands),
                        env,
                        storage,
                    ) && !matches!(fts_read, Read::Rows(..))
                    {
                        let sub =
                            crate::explain::read(&fts_read, &t.def, &storage.indexes_of(t.table));
                        out.nest(|out| out.push(sub));
                    }
                }
            }
            None => out.push(line),
        }
        Ok(())
    }

    /// The name `EXPLAIN` gives slot `i` of the plan's input.
    pub(super) fn slot_name(&self, i: usize) -> String {
        match &self.source {
            // The plan's expressions read the columns it reads, in order, then its JSON-path
            // projections, then its full-text calls.
            Source::Table(t) => match t.columns.get(i) {
                Some(c) => t.def.columns[c.index()].name.clone(),
                None => {
                    let off = i - t.columns.len();
                    if let Some(p) = t.scan.projs.get(off) {
                        crate::explain::json_path_text(p, &t.def)
                    } else if let Some(f) = &t.fts
                        && let Some(c) = f.calls.get(off - t.scan.projs.len())
                    {
                        c.label()
                    } else {
                        format!("${i}")
                    }
                }
            },
            Source::Join(j) => j.output_slot_name(i),
            _ => format!("${i}"),
        }
    }

    pub(super) fn count(&self, c: &Count, env: &Env<'_>, clause: &str) -> Result<Option<usize>> {
        match c {
            Count::Const(n) => Ok(Some(*n)),
            Count::Expr(e) => match eval_row(e, &[], &[], env)? {
                Value::Null => Ok(None),
                v if v.as_i64().is_some() => {
                    let n = v.as_i64().expect("checked integer");
                    usize::try_from(n)
                        .map(Some)
                        .map_err(|_| Error::InvalidQuery {
                            kind: if clause == "OFFSET" {
                                rizzdb_core::QueryErrorKind::InvalidRowCountInResultOffsetClause
                            } else {
                                rizzdb_core::QueryErrorKind::InvalidRowCountInLimitClause
                            },
                            message: format!("{clause} must not be negative (got {n})"),
                        })
                }
                other => Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::DatatypeMismatch,
                    message: format!("{clause} expression must evaluate to integer, got {other:?}"),
                }),
            },
        }
    }

    /// The ends that answer `MIN` or `MAX` (`true`) of each output of `wanted` (an output
    /// position each, which must be a column of the plan's one table), when the plan keeps every
    /// row its filter keeps and the ends answer that filter (docs/internals/query-execution.md: `IndexExtremes`).
    pub(crate) fn extremes(
        &self,
        wanted: &[(usize, bool)],
        env: &Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Option<(TableId, Vec<crate::access::Extreme>)>> {
        let Source::Table(t) = &self.source else {
            return Ok(None);
        };
        if t.fts.is_some()
            || self.distinct
            || !self.distinct_on.is_empty()
            || !self.sort.is_empty()
            || self.limit.is_some()
            || !matches!(self.offset, Count::Const(0))
        {
            return Ok(None);
        }
        let mut cols = Vec::with_capacity(wanted.len());
        for &(pos, max) in wanted {
            let Some(TypedExpr::Column(b)) = self.outputs.get(pos) else {
                return Ok(None);
            };
            let Some(&c) = t.columns.get(b.slot.0).filter(|_| b.depth == 0) else {
                return Ok(None);
            };
            cols.push((c, max));
        }
        let target = t.target(t.columns.len(), false);
        Ok(crate::access::extremes(&t.facts, &target, &cols, env, storage)?.map(|e| (t.table, e)))
    }

    /// The read a table plan without outputs is counted from, when it answers the whole
    /// filter without reading rows: an ordered index's ranges, an exact scalar bitmap scan, the
    /// rows a JSON-path bitmap gives, or nothing; else `None`.
    pub(super) fn count_read(
        &self,
        env: &Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Option<(&TableSource, Read)>> {
        let Source::Table(t) = &self.source else {
            return Ok(None);
        };
        if t.fts.is_some() || t.outputs_read || self.distinct || !self.distinct_on.is_empty() {
            return Ok(None);
        }
        let target = t.target(0, false);
        let (read, exact) = choose(&t.facts, &target, None, env, storage)?;
        Ok((exact
            && matches!(
                read,
                Read::Index(_, _, rizzdb_txn::IndexKeep::All)
                    | Read::Bitmap(..)
                    | Read::Rows(..)
                    | Read::Nothing
            ))
        .then_some((t, read)))
    }

    /// The `EXPLAIN` line of the read [`Self::count_read`] (or a live-count / banded-bitmap count)
    /// gives, if any.
    pub(crate) fn count_read_line(
        &self,
        env: &Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Option<String>> {
        if let Some((t, read)) = self.count_read(env, storage)? {
            return Ok(Some(crate::explain::read(
                &read,
                &t.def,
                &storage.indexes_of(t.table),
            )));
        }
        let Source::Table(t) = &self.source else {
            return Ok(None);
        };
        if t.outputs_read || self.distinct || !self.distinct_on.is_empty() {
            return Ok(None);
        }
        if let Some(f) = &t.fts {
            if f.wheres.is_empty() {
                return Ok(None);
            }
            let target = t.target(0, false);
            if f.non_fts_facts.conjuncts == 0 {
                return Ok(Some(format!("FtsIndexScan {}", t.def.name)));
            }
            let indexes = storage.indexes_of(t.table);
            if crate::access::can_exact_bitmap_filter(
                &f.non_fts_facts,
                &target,
                &indexes,
                false,
                env,
                storage,
            )? {
                return Ok(Some(format!("FtsIndexScan {} + BitmapScan", t.def.name)));
            }
            return crate::access::banded_bitmap_explain(&f.non_fts_facts, &target, env, storage);
        }
        if t.facts.conjuncts == 0 && storage.table_row_count(t.table)?.is_some() {
            return Ok(Some(format!("BitmapLiveCount {}", t.def.name)));
        }
        let target = t.target(0, false);
        crate::access::banded_bitmap_explain(&t.facts, &target, env, storage)
    }

    /// How many rows a table plan without outputs reads, when an index, live bitmap, banded
    /// bitmap, or FTS candidate intersection answers the count without scanning the full table;
    /// else `None`.
    pub(crate) fn count_in_index(
        &self,
        env: &Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Option<u64>> {
        if let Some((_, read)) = self.count_read(env, storage)? {
            match read {
                Read::Index(i, ranges, rizzdb_txn::IndexKeep::All) => {
                    let mut n = 0u64;
                    for r in &ranges {
                        env.rc.check_cancel()?;
                        if !r.is_empty() {
                            match storage.index_range_count(i, r) {
                                Ok(c) => n = n.saturating_add(c),
                                // An index that stopped covering the snapshot: the rows are read instead.
                                Err(Error::NotCovered(_)) => return Ok(None),
                                Err(e) => return Err(e),
                            }
                        }
                    }
                    return Ok(Some(n));
                }
                Read::Bitmap(scan) => return Ok(storage.bitmap_rows(&scan)?.map(|c| c.len())),
                Read::Rows(ids, _) => return Ok(Some(ids.len() as u64)),
                Read::Nothing => return Ok(Some(0)),
                _ => {}
            }
        }
        let Source::Table(t) = &self.source else {
            return Ok(None);
        };
        if t.outputs_read || self.distinct || !self.distinct_on.is_empty() {
            return Ok(None);
        }
        if let Some(f) = &t.fts {
            let Some(fts_cands) = fts::resolve_where_candidates(f, t.table, &t.def, env, storage)?
            else {
                return Ok(None);
            };
            if fts_cands.is_empty() {
                return Ok(Some(0));
            }
            if f.non_fts_facts.conjuncts == 0 {
                return Ok(Some(fts_cands.len()));
            }
            let target = t.target(0, false);
            let indexes = storage.indexes_of(t.table);
            if let Some(res) = crate::access::exact_bitmap_filter_rows_with_base(
                &f.non_fts_facts,
                &target,
                &indexes,
                Some(&fts_cands),
                env,
                storage,
            )? {
                return Ok(Some(match res {
                    Ok(bm) => bm.len(),
                    Err(()) => 0,
                }));
            }
            return Ok(None);
        }
        if t.facts.conjuncts == 0
            && let Some(n) = storage.table_row_count(t.table)?
        {
            return Ok(Some(n));
        }
        let target = t.target(0, false);
        crate::access::banded_bitmap_count(&t.facts, &target, None, env, storage)
    }
}
