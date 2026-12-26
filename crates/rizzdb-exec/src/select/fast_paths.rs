//! Bitmap group/conditional count pushdowns, scan/read opening, and late Top-N/FTS fast paths.

use super::*;

impl SelectPlan {
    /// Resolves output position `pos` to a single-column scalar or JSON-path bitmap grouping
    /// target on a single-table source without `DISTINCT`.
    pub(super) fn bitmap_group_target(
        &self,
        pos: usize,
    ) -> Option<(&TableSource, crate::access::BitmapGroupTarget)> {
        let Source::Table(t) = &self.source else {
            return None;
        };
        if self.distinct {
            return None;
        }
        if let Some(f) = &t.fts
            && f.wheres.is_empty()
        {
            return None;
        }
        let TypedExpr::Column(b) = self.outputs.get(pos)? else {
            return None;
        };
        if b.depth != 0 {
            return None;
        }
        if let Some(&col) = t.columns.get(b.slot.0) {
            return Some((t, crate::access::BitmapGroupTarget::Scalar(col)));
        }
        let proj = t.scan.projs.get(b.slot.0.checked_sub(t.columns.len())?)?;
        Some((
            t,
            crate::access::BitmapGroupTarget::Json {
                column: proj.column,
                path: proj.path.clone(),
                target: proj.target_type,
            },
        ))
    }

    /// Returns the `EXPLAIN` operator line for a bitmap-backed `GROUP BY` count, if applicable.
    pub(crate) fn bitmap_group_explain(
        &self,
        pos: usize,
        env: &Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Option<String>> {
        let Some((t, group)) = self.bitmap_group_target(pos) else {
            return Ok(None);
        };
        let target = t.target(t.columns.len(), false);
        let facts = t.fts.as_ref().map_or(&t.facts, |f| &f.non_fts_facts);
        let Some(mut line) =
            crate::access::bitmap_group_explain(facts, &target, &group, env, storage)?
        else {
            return Ok(None);
        };
        if t.fts.is_some() {
            line.push_str(" + FtsIndexScan");
        }
        Ok(Some(line))
    }

    /// Computes exact `(group_value, count)` pairs for `GROUP BY` output `pos` via bitmap /
    /// JSON-path bitmap indexes (optionally intersected with FTS candidates); `None` when not
    /// eligible or not covered.
    pub(crate) fn bitmap_group_counts(
        &self,
        pos: usize,
        env: &Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Option<Vec<(Value, usize)>>> {
        let Some((t, group)) = self.bitmap_group_target(pos) else {
            return Ok(None);
        };
        let target = t.target(t.columns.len(), false);
        if let Some(f) = &t.fts {
            let Some(fts_cands) = fts::resolve_where_candidates(f, t.table, &t.def, env, storage)?
            else {
                return Ok(None);
            };
            return crate::access::bitmap_group_counts(
                &f.non_fts_facts,
                &target,
                &group,
                Some(&fts_cands),
                env,
                storage,
            );
        }
        crate::access::bitmap_group_counts(&t.facts, &target, &group, None, env, storage)
    }

    /// Resolves conditional-count aggregate specs against a single-table source's `outputs`.
    pub(super) fn resolve_bitmap_cond_aggs<'a>(
        &'a self,
        specs: &[CondAggSpec],
    ) -> Option<(&'a TableSource, Vec<crate::access::BitmapCondAgg<'a>>)> {
        let Source::Table(t) = &self.source else {
            return None;
        };
        if self.distinct {
            return None;
        }
        if let Some(f) = &t.fts
            && f.wheres.is_empty()
        {
            return None;
        }
        let unwrap_int_const = |mut e: &TypedExpr| -> Option<i64> {
            loop {
                match e {
                    TypedExpr::Literal(Value::Int16(n), _) => return Some(i64::from(*n)),
                    TypedExpr::Literal(Value::Int32(n), _) => return Some(i64::from(*n)),
                    TypedExpr::Literal(Value::Int64(n), _) => return Some(*n),
                    TypedExpr::Cast {
                        expr,
                        target:
                            rizzdb_core::CastTarget::Scalar {
                                data_type: DataType::Int16 | DataType::Int32 | DataType::Int64,
                                ..
                            },
                    } => e = expr,
                    _ => return None,
                }
            }
        };
        let is_null_const = |mut e: &TypedExpr| -> bool {
            loop {
                match e {
                    TypedExpr::Literal(Value::Null, _) => return true,
                    TypedExpr::Cast { expr, .. } => e = expr,
                    _ => return false,
                }
            }
        };
        let is_non_null_const = |mut e: &TypedExpr| -> bool {
            loop {
                match e {
                    TypedExpr::Literal(v, _) => return *v != Value::Null,
                    TypedExpr::Cast { expr, .. } => e = expr,
                    _ => return false,
                }
            }
        };
        let single_scalar_slot = |pred: &TypedExpr| -> Option<(ColumnId, usize)> {
            const VOLATILE_OR_FTS: &[&str] = &[
                "NEXTVAL",
                "SETVAL",
                "CURRVAL",
                "LASTVAL",
                "RANDOM",
                "GEN_RANDOM_UUID",
            ];
            let mut bad = false;
            let mut slot_found: Option<usize> = None;
            walk(pred, |n| match n {
                TypedExpr::ScalarSubquery { .. }
                | TypedExpr::ArraySubquery { .. }
                | TypedExpr::Exists { .. }
                | TypedExpr::InSubquery { .. }
                | TypedExpr::Window { .. } => bad = true,
                TypedExpr::Func { name, .. }
                    if crate::fts::is_fts(name)
                        || VOLATILE_OR_FTS.iter().any(|v| name.eq_ignore_ascii_case(v)) =>
                {
                    bad = true;
                }
                TypedExpr::Column(b) => {
                    if b.depth != 0 {
                        bad = true;
                    } else {
                        match slot_found {
                            None => slot_found = Some(b.slot.0),
                            Some(prev) if prev == b.slot.0 => {}
                            Some(_) => bad = true,
                        }
                    }
                }
                _ => {}
            });
            if bad {
                return None;
            }
            let slot = slot_found?;
            let &col = t.columns.get(slot)?;
            Some((col, slot))
        };

        let mut items = Vec::with_capacity(specs.len());
        for spec in specs {
            match *spec {
                CondAggSpec::CountStar => items.push(crate::access::BitmapCondAgg::CountStar),
                CondAggSpec::CountFilter(pos) => {
                    let pred = self.outputs.get(pos)?;
                    let (col, slot) = single_scalar_slot(pred)?;
                    items.push(crate::access::BitmapCondAgg::CountCond { col, slot, pred });
                }
                CondAggSpec::CountCase(pos) => {
                    let TypedExpr::Case {
                        operand: None,
                        branches,
                        else_expr,
                        ..
                    } = self.outputs.get(pos)?
                    else {
                        return None;
                    };
                    if branches.len() != 1
                        || !is_non_null_const(&branches[0].1)
                        || !else_expr.as_deref().is_none_or(is_null_const)
                    {
                        return None;
                    }
                    let pred = &branches[0].0;
                    let (col, slot) = single_scalar_slot(pred)?;
                    items.push(crate::access::BitmapCondAgg::CountCond { col, slot, pred });
                }
                CondAggSpec::SumCase(pos) => {
                    let TypedExpr::Case {
                        operand: None,
                        branches,
                        else_expr,
                        ..
                    } = self.outputs.get(pos)?
                    else {
                        return None;
                    };
                    if branches.len() != 1 || unwrap_int_const(&branches[0].1) != Some(1) {
                        return None;
                    }
                    let else_zero = match else_expr.as_deref() {
                        None => false,
                        Some(e) if is_null_const(e) => false,
                        Some(e) if unwrap_int_const(e) == Some(0) => true,
                        _ => return None,
                    };
                    let pred = &branches[0].0;
                    let (col, slot) = single_scalar_slot(pred)?;
                    items.push(crate::access::BitmapCondAgg::SumCond {
                        col,
                        slot,
                        pred,
                        else_zero,
                    });
                }
            }
        }
        Some((t, items))
    }

    /// Returns the `EXPLAIN` operator line for bitmap-backed conditional counts, if applicable.
    pub(crate) fn bitmap_conditional_explain(
        &self,
        specs: &[CondAggSpec],
        env: &Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Option<String>> {
        let Some((t, items)) = self.resolve_bitmap_cond_aggs(specs) else {
            return Ok(None);
        };
        let target = t.target(t.columns.len(), false);
        let facts = t.fts.as_ref().map_or(&t.facts, |f| &f.non_fts_facts);
        let Some(mut line) =
            crate::access::bitmap_conditional_explain(facts, &target, &items, env, storage)?
        else {
            return Ok(None);
        };
        if t.fts.is_some() {
            line.push_str(" + FtsIndexScan");
        }
        Ok(Some(line))
    }

    /// Evaluates ungrouped conditional-count aggregates directly over bitmap histograms.
    pub(crate) fn bitmap_conditional_counts(
        &self,
        specs: &[CondAggSpec],
        env: &Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Option<Vec<Value>>> {
        let Some((t, items)) = self.resolve_bitmap_cond_aggs(specs) else {
            return Ok(None);
        };
        let target = t.target(t.columns.len(), false);
        if let Some(f) = &t.fts {
            let Some(fts_cands) = fts::resolve_where_candidates(f, t.table, &t.def, env, storage)?
            else {
                return Ok(None);
            };
            return crate::access::bitmap_conditional_counts(
                &f.non_fts_facts,
                &target,
                &items,
                Some(&fts_cands),
                env,
                storage,
            );
        }
        crate::access::bitmap_conditional_counts(&t.facts, &target, &items, None, env, storage)
    }

    /// The source's batches of input rows, and whether its read answers the whole filter;
    /// `keep` is how many rows the limit and offset take.
    pub(super) fn open<'a>(
        &'a self,
        env: &Env<'a>,
        storage: &'a dyn Storage,
        keep: Option<usize>,
        keys: Option<(usize, Vec<Value>)>,
    ) -> Result<(Input<'a>, bool)> {
        let t = match &self.source {
            Source::Table(t) => t,
            Source::OneRow => return Ok((Input::OneRow(true), false)),
            Source::Join(j) => return Ok((Input::Join(Box::new(j.open(*env, storage)?)), false)),
            Source::Derived(d) => return Ok((Input::Derived(d.run(*env, storage)?), false)),
            Source::Union(u) => {
                if u.ops.iter().all(|(op, _)| *op == rizzdb_sql::SetOp::Union) {
                    let rows = UnionRows {
                        arms: &u.arms,
                        distinct_arms: u.distinct_arms,
                        next: 0,
                        current: None,
                        env: *env,
                        storage,
                        seen: HashSet::new(),
                        held: Reservation::new(env.rc),
                        max_batch_bytes: 0,
                        spilled: None,
                    };
                    return Ok((Input::Derived(Box::new(rows)), false));
                }
                let rows = open_set_op_rows(&u.arms, &u.ops, *env, storage)?;
                return Ok((Input::Derived(rows), false));
            }
            Source::Aggregate(a) => {
                return Ok((Input::Derived(a.fold(*env, storage)?), false));
            }
            Source::Window(w) => {
                return Ok((Input::Derived(w.run(*env, storage)?), false));
            }
            Source::ProjectSet(p) => {
                return Ok((Input::Derived(p.run(*env, storage)?), false));
            }
        };
        let columns: &'a [ColumnId] = &t.columns;
        let mut target = t.target(t.projected_cols(), false);
        if let Some(f) = &t.fts {
            let (within_top_k, top_k_empty) = if f.top_k.is_some() && f.non_fts_facts.conjuncts > 0
            {
                let indexes = storage.indexes_of(t.table);
                match crate::access::exact_bitmap_filter_rows(
                    &f.non_fts_facts,
                    &target,
                    &indexes,
                    env,
                    storage,
                )? {
                    Some(Ok(c)) => (Some(c), false),
                    Some(Err(())) => (None, true),
                    None => (None, false),
                }
            } else {
                (None, false)
            };
            let fetch_ids = |ids: &[RowId]| -> Result<Batch> {
                if t.scan.projs.is_empty() {
                    storage.rows_by_id(t.table, ids, columns)
                } else {
                    storage.rows_by_id_with_json(t.table, ids, columns, &t.scan.projs)
                }
            };
            let read_matched = |matched: &rizzdb_txn::Candidates| -> Result<Batches<'a>> {
                let matched_target = t.target(t.projected_cols(), !f.non_fts_filter_has_fts);
                let (read, _) = choose_with_base(
                    &f.non_fts_facts,
                    &matched_target,
                    keep,
                    Some(matched),
                    env,
                    storage,
                )?;
                Self::read(t, read, columns, f.non_fts_filter.as_ref(), env, storage)
            };
            let batches = fts::open(
                f,
                t.table,
                &t.def,
                within_top_k.as_ref(),
                top_k_empty,
                env,
                storage,
                fetch_ids,
                read_matched,
                || {
                    let (read, _) = choose(&t.facts, &target, keep, env, storage)?;
                    Self::read(t, read, columns, None, env, storage)
                },
            )?;
            return Ok((Input::Table(charged(batches, env.rc)), false));
        }
        target.filters = self.filter.is_some();
        let keyed = keys.map(|(slot, values)| t.facts.with_in(slot, values));
        let facts = keyed.as_ref().unwrap_or(&t.facts);
        let (read, exact) = choose(facts, &target, keep, env, storage)?;
        let exact = exact
            || (matches!(read, Read::Full) && keyed.is_none() && t.scan_answers(env, storage));
        // A read that answers the filter reads no column the outputs do not.
        let columns = if exact && !t.outputs_read && !matches!(read, Read::Full) {
            &[]
        } else {
            columns
        };
        let batches = Self::read(t, read, columns, self.filter.as_ref(), env, storage)?;
        Ok((Input::Table(charged(batches, env.rc)), exact))
    }

    /// The batches of `read`; `filter`, over `t`'s columns, is what a [`Read::Stop`] keeps
    /// rows by. A read of the plan's columns carries the scan's JSON-path reads after them,
    /// pushed directly into shredded columnar `multi_get` / `bitmap_scan` where supported.
    pub(super) fn read<'a>(
        t: &'a TableSource,
        read: Read,
        columns: &'a [ColumnId],
        filter: Option<&TypedExpr>,
        env: &Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Batches<'a>> {
        let projs: &'a [rizzdb_core::JsonPathProj] =
            if !t.scan.projs.is_empty() && columns.len() == t.columns.len() {
                &t.scan.projs
            } else {
                &[]
            };
        Ok(match read {
            Read::Stop(index, ranges, stop) => {
                let prefilter_exact = matches!(
                    stop.prefilter,
                    Some(
                        crate::access::Prefilter::Bitmap(_, true)
                            | crate::access::Prefilter::Rows(_, _, true)
                    )
                );
                // Without the filter (and without an exact prefilter), the scan's rows.
                if filter.is_none() && !prefilter_exact {
                    return storage.scan(t.table, columns, t.scan_filters(env));
                }
                let stop_cols = if projs.is_empty() { columns } else { &t.fetch };
                if let Some(batches) =
                    stop_read(t, index, &ranges, &stop, stop_cols, filter, env, storage)?
                {
                    if projs.is_empty() {
                        Box::new(batches.into_iter().map(Ok))
                    } else {
                        let keep = columns.len();
                        Box::new(batches.into_iter().map(move |b| {
                            Ok(crate::storage::project_json(b, keep, projs, &t.sources))
                        }))
                    }
                } else if let Some(fallback) = stop.fallback {
                    return Self::read(t, *fallback, columns, filter, env, storage);
                } else if let Some(crate::access::Prefilter::Rows(set, _, _)) = &stop.prefilter {
                    let ids: Vec<RowId> = set.iter().map(RowId::new).collect();
                    let mut held = Reservation::new(env.rc);
                    held.grow(ids.len().saturating_mul(std::mem::size_of::<RowId>()))?;
                    crate::storage::rows_by_ids_with_json(
                        storage,
                        t.table,
                        columns,
                        projs,
                        ids,
                        Some(held),
                    )
                } else {
                    storage.scan(t.table, columns, t.scan_filters(env))?
                }
            }
            Read::Full => storage.scan(t.table, columns, t.scan_filters(env))?,
            Read::Nothing => Box::new(std::iter::empty()),
            Read::Bitmap(scan) => {
                let res = if projs.is_empty() {
                    storage.bitmap_scan(&scan, columns)
                } else {
                    storage.bitmap_scan_with_json(&scan, columns, projs)
                };
                match res {
                    Err(Error::NotCovered { .. }) => {
                        storage.scan(t.table, columns, t.scan_filters(env))?
                    }
                    other => Box::new(std::iter::once(other)),
                }
            }
            Read::Rows(ids, _) => {
                let mut held = Reservation::new(env.rc);
                held.grow(ids.len().saturating_mul(std::mem::size_of::<RowId>()))?;
                crate::storage::rows_by_ids_with_json(
                    storage,
                    t.table,
                    columns,
                    projs,
                    ids,
                    Some(held),
                )
            }
            other @ (Read::Points(_) | Read::Index(..)) => {
                if projs.is_empty() {
                    Self::read_rows(t, other, columns, filter, env, storage)?
                } else {
                    let batches = Self::read_rows(t, other, &t.fetch, filter, env, storage)?;
                    let keep = columns.len();
                    Box::new(batches.map(move |b| {
                        b.map(|b| crate::storage::project_json(b, keep, projs, &t.sources))
                    }))
                }
            }
        })
    }

    pub(super) fn read_rows<'a>(
        t: &'a TableSource,
        read: Read,
        columns: &'a [ColumnId],
        filter: Option<&TypedExpr>,
        env: &Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Batches<'a>> {
        Ok(match read {
            Read::Stop(index, ranges, stop) => {
                let prefilter_exact = matches!(
                    stop.prefilter,
                    Some(
                        crate::access::Prefilter::Bitmap(_, true)
                            | crate::access::Prefilter::Rows(_, _, true)
                    )
                );
                // Without the filter (and without an exact prefilter), the scan's rows.
                if filter.is_none() && !prefilter_exact {
                    return storage.scan(t.table, columns, t.scan_filters(env));
                }
                if let Some(batches) =
                    stop_read(t, index, &ranges, &stop, columns, filter, env, storage)?
                {
                    Box::new(batches.into_iter().map(Ok))
                } else if let Some(fallback) = stop.fallback {
                    return Self::read_rows(t, *fallback, columns, filter, env, storage);
                } else if let Some(crate::access::Prefilter::Rows(set, _, _)) = &stop.prefilter {
                    let ids: Vec<RowId> = set.iter().map(RowId::new).collect();
                    let mut held = Reservation::new(env.rc);
                    held.grow(ids.len().saturating_mul(std::mem::size_of::<RowId>()))?;
                    crate::storage::rows_by_ids(storage, t.table, columns, ids, Some(held))
                } else {
                    storage.scan(t.table, columns, t.scan_filters(env))?
                }
            }
            Read::Full => storage.scan(t.table, columns, t.scan_filters(env))?,
            Read::Nothing => Box::new(std::iter::empty()),
            Read::Points(keys) => {
                Box::new(std::iter::once(storage.pk_points(t.table, &keys, columns)))
            }
            Read::Index(i, ranges, keep) => storage.index_ranges(i, &ranges, &keep, columns)?,
            // An index that stopped covering the snapshot since the choice: the scan reads
            // the same rows.
            Read::Bitmap(scan) => match storage.bitmap_scan(&scan, columns) {
                Err(Error::NotCovered { .. }) => {
                    storage.scan(t.table, columns, t.scan_filters(env))?
                }
                other => Box::new(std::iter::once(other)),
            },
            Read::Rows(ids, _) => {
                let mut held = Reservation::new(env.rc);
                held.grow(ids.len().saturating_mul(std::mem::size_of::<RowId>()))?;
                crate::storage::rows_by_ids(storage, t.table, columns, ids, Some(held))
            }
        })
    }

    /// Two-phase late materialization for bounded single-table Top-N (`ORDER BY ... LIMIT k`).
    ///
    /// Stage 1 reads only the columns required for filtering and sorting into a bounded Top-N
    /// max-heap of `(sort_keys, seq, RowId)`. Stage 2 fetches full payload columns, JSON
    /// projections, and FTS BM25 scores strictly for the `<= limit` winning `RowId`s.
    ///
    /// Also avoids scoring all FTS matches when `choose_with_base` selects `Read::Stop` over an
    /// ordered index: runs `stop_read` first and decorates only the `<= k` returned rows with
    /// `fts::decorate_batch`.
    ///
    /// Once `choose` / `choose_with_base` has been invoked, any fallback reuses the already-chosen
    /// `Read` directly rather than re-running index/JSON candidate resolution.
    pub(super) fn try_run_late_top_n<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
        offset: usize,
        k: usize,
        limit: Option<usize>,
    ) -> Result<Option<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>>> {
        const LATE_TOP_N_MAX_KEEP: usize = 4_096;
        const LATE_MIN_ROWS: usize = 256;
        const VOLATILE: &[&str] = &[
            "NEXTVAL",
            "SETVAL",
            "CURRVAL",
            "LASTVAL",
            "RANDOM",
            "GEN_RANDOM_UUID",
        ];
        let Source::Table(t) = &self.source else {
            return Ok(None);
        };
        if self.distinct || self.sort.is_empty() || k == 0 || k > LATE_TOP_N_MAX_KEEP {
            return Ok(None);
        }
        let has_unsafe = |e: &TypedExpr| -> bool {
            let mut bad = false;
            walk(e, |n| match n {
                TypedExpr::ScalarSubquery { .. }
                | TypedExpr::ArraySubquery { .. }
                | TypedExpr::Exists { .. }
                | TypedExpr::InSubquery { .. }
                | TypedExpr::Window { .. } => bad = true,
                TypedExpr::Func { name, .. }
                    if VOLATILE.iter().any(|v| name.eq_ignore_ascii_case(v)) =>
                {
                    bad = true;
                }
                _ => {}
            });
            bad
        };
        if self.outputs.iter().any(has_unsafe) || self.filter.iter().any(has_unsafe) {
            return Ok(None);
        }

        let base_cols = t.columns.len();
        let proj_end = base_cols + t.scan.projs.len();
        let skips_fts_bm25 = t.fts.as_ref().is_some_and(Fts::has_bm25);

        // Two-phase late materialization for `ORDER BY bm25(...) DESC, <tie_keys...> LIMIT k`:
        // when many rows tie at the k-th BM25 score, fetch only the tie-breaker columns for the
        // tied rows into a bounded heap and materialize payload columns strictly for the `<= k`
        // winners.
        if let Some(f) = &t.fts
            && let Some(tk) = &f.top_k
            && tk.ties
            && self.sort.len() >= 2
            && let Some(iter) = self.try_late_fts_top_k_ties(t, f, offset, k, env, storage)?
        {
            return Ok(Some(iter));
        }

        // Quick static check BEFORE calling `choose`: even in the best case (`exact == true`,
        // where only `ORDER BY` slots are needed in Stage 1), verify late materialization would
        // skip meaningful payload work (or FTS BM25 scoring).
        let mut sort_only_slots: Vec<usize> = Vec::new();
        for &(out_pos, _) in &self.sort {
            collect_slots(&self.outputs[out_pos], &mut sort_only_slots);
        }
        sort_only_slots.sort_unstable();
        sort_only_slots.dedup();
        if sort_only_slots.iter().any(|&s| s >= proj_end) {
            return Ok(None);
        }
        let payload_worth_skipping = |col_slots: &[usize], proj_slots: &[usize]| -> bool {
            let skipped_cols = base_cols.saturating_sub(col_slots.len());
            let skips_var_col = (0..base_cols).filter(|i| !col_slots.contains(i)).any(|i| {
                matches!(
                    t.def.columns[t.columns[i].index()].data_type,
                    DataType::Text | DataType::Json | DataType::Bytes | DataType::Array(_)
                )
            });
            let skips_projs = proj_slots.len() < t.scan.projs.len();
            skips_projs || skips_fts_bm25 || skipped_cols >= 2 || skips_var_col
        };
        {
            let best_cols: Vec<usize> = sort_only_slots
                .iter()
                .copied()
                .filter(|&s| s < base_cols)
                .collect();
            let best_projs: Vec<usize> = sort_only_slots
                .iter()
                .copied()
                .filter(|&s| s >= base_cols)
                .map(|s| s - base_cols)
                .collect();
            if !payload_worth_skipping(&best_cols, &best_projs) {
                return Ok(None);
            }
        }
        if let Some(f) = &t.fts
            && (f.top_k.is_some() || f.wheres.is_empty() || f.non_fts_filter_has_fts)
        {
            return Ok(None);
        }

        let (read, exact, active_filter) = if let Some(f) = &t.fts {
            let Some(matched) = fts::resolve_where_candidates(f, t.table, &t.def, &env, storage)?
            else {
                return Ok(None);
            };
            if matched.is_empty() {
                return Ok(Some(Box::new(std::iter::empty())));
            }
            let matched_target = t.target(t.projected_cols(), true);
            let (read, exact) = choose_with_base(
                &f.non_fts_facts,
                &matched_target,
                Some(k),
                Some(&matched),
                &env,
                storage,
            )?;
            if let Read::Stop(index, ranges, stop) = read {
                let stop_cols: &[ColumnId] = if t.scan.projs.is_empty() {
                    &t.columns
                } else {
                    &t.fetch
                };
                if let Some(batches) = stop_read(
                    t,
                    index,
                    &ranges,
                    &stop,
                    stop_cols,
                    f.non_fts_filter.as_ref(),
                    &env,
                    storage,
                )? {
                    return self
                        .finish_fts_stop_batches(t, f, batches, offset, k, env, storage)
                        .map(Some);
                }
                let ids: Vec<RowId> = matched.iter().map(RowId::new).collect();
                (
                    Read::Rows(ids, Vec::new()),
                    false,
                    f.non_fts_filter.as_ref(),
                )
            } else {
                (read, exact, f.non_fts_filter.as_ref())
            }
        } else {
            let target = t.target(t.projected_cols(), self.filter.is_some());
            let (read, exact) = choose(&t.facts, &target, Some(k), &env, storage)?;
            let exact = exact || (matches!(read, Read::Full) && t.scan_answers(&env, storage));
            (read, exact, self.filter.as_ref())
        };

        if matches!(read, Read::Nothing) {
            return Ok(Some(Box::new(std::iter::empty())));
        }

        // Helper to execute the already-chosen `Read` via the standard `Sorted` + `Emit` pipeline
        // without re-running `choose` / `json_read` / `fts_matched`.
        let fallback_with_read =
            |chosen: Read,
             chosen_exact: bool|
             -> Result<Option<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>>> {
                if let Some(f) = &t.fts {
                    let batches = Self::read(
                        t,
                        chosen,
                        &t.columns,
                        f.non_fts_filter.as_ref(),
                        &env,
                        storage,
                    )?;
                    let table = t.table;
                    let def = &t.def;
                    let decorated = charged(batches, env.rc).filter_map(move |b| match b {
                        Err(e) => Some(Err(e)),
                        Ok(b) if b.row_ids.is_empty() => None,
                        Ok(b) => Some(fts::decorate_batch(f, table, def, b, &env, storage)),
                    });
                    let input = Input::Table(Box::new(decorated));
                    let compiled = self.compiled_for(&env, false)?;
                    let rows = Rows {
                        visible: self.visible,
                        distinct: self.distinct,
                        compiled,
                        env,
                        storage,
                        input,
                        seen: HashSet::new(),
                        held: Reservation::new(env.rc),
                        max_batch_bytes: 0,
                        spilled: None,
                    };
                    let sorted = Sorted::new(rows, self, Some(k), storage)?;
                    return Ok(Some(Box::new(Emit {
                        rows: Box::new(sorted),
                        skip: offset,
                        left: limit,
                        types: &self.types[..self.visible],
                    })));
                }
                let cols: &'a [ColumnId] =
                    if chosen_exact && !t.outputs_read && !matches!(chosen, Read::Full) {
                        &[]
                    } else {
                        &t.columns
                    };
                let batches = Self::read(t, chosen, cols, self.filter.as_ref(), &env, storage)?;
                let compiled = self.compiled_for(&env, chosen_exact)?;
                let rows = Rows {
                    visible: self.visible,
                    distinct: self.distinct,
                    compiled,
                    env,
                    storage,
                    input: Input::Table(charged(batches, env.rc)),
                    seen: HashSet::new(),
                    held: Reservation::new(env.rc),
                    max_batch_bytes: 0,
                    spilled: None,
                };
                let sorted = Sorted::new(rows, self, Some(k), storage)?;
                Ok(Some(Box::new(Emit {
                    rows: Box::new(sorted),
                    skip: offset,
                    left: limit,
                    types: &self.types[..self.visible],
                })))
            };

        if !matches!(
            read,
            Read::Full
                | Read::Bitmap(..)
                | Read::Rows(..)
                | Read::Index(_, _, rizzdb_txn::IndexKeep::All)
        ) {
            return fallback_with_read(read, exact);
        }

        // Collect all input slots referenced by the active residual filter and ORDER BY expressions.
        let mut needed_slots = sort_only_slots;
        if !exact && let Some(flt) = active_filter {
            collect_slots(flt, &mut needed_slots);
            needed_slots.sort_unstable();
            needed_slots.dedup();
        }
        if needed_slots.iter().any(|&s| s >= proj_end) {
            return fallback_with_read(read, exact);
        }

        let mut p1_col_slots: Vec<usize> = Vec::new();
        let mut p1_proj_slots: Vec<usize> = Vec::new();
        for &s in &needed_slots {
            if s < base_cols {
                p1_col_slots.push(s);
            } else {
                p1_proj_slots.push(s - base_cols);
            }
        }
        if !payload_worth_skipping(&p1_col_slots, &p1_proj_slots) {
            return fallback_with_read(read, exact);
        }
        let min_cands = k.saturating_mul(4).max(LATE_MIN_ROWS);
        let enough_rows = match &read {
            Read::Rows(ids, _) => {
                if skips_fts_bm25 {
                    ids.len() > k
                } else {
                    ids.len() >= min_cands
                }
            }
            _ if !skips_fts_bm25 => storage
                .table_rows_estimate(t.table)
                .is_none_or(|n| n >= min_cands as u64),
            _ => true,
        };
        if !enough_rows
            || (matches!(&read, Read::Full) && p1_col_slots.is_empty() && p1_proj_slots.is_empty())
        {
            return fallback_with_read(read, exact);
        }

        let p1_cols: Vec<ColumnId> = p1_col_slots.iter().map(|&i| t.columns[i]).collect();
        let p1_projs: Vec<rizzdb_core::JsonPathProj> = p1_proj_slots
            .iter()
            .map(|&i| t.scan.projs[i].clone())
            .collect();
        let mut slot_map: std::collections::HashMap<usize, usize> =
            std::collections::HashMap::with_capacity(needed_slots.len());
        for (compact, &orig) in p1_col_slots.iter().enumerate() {
            slot_map.insert(orig, compact);
        }
        for (j, &proj_i) in p1_proj_slots.iter().enumerate() {
            slot_map.insert(base_cols + proj_i, p1_cols.len() + j);
        }

        let compile_p1 = |expr: &TypedExpr, as_filter: bool| -> Result<Arc<CompiledExpr>> {
            let mut e = expr.clone();
            remap_slot_map(&mut e, &slot_map);
            bind_params(&mut e, Some(env.params))?;
            let compiled = if as_filter {
                crate::vector::compile_typed_filter(&e)
            } else {
                compile_typed_expr(&e)
            };
            compiled.map(Arc::new).ok_or_else(|| Error::InvalidQuery {
                message: "expression outside the evaluator".into(),
            })
        };
        let p1_filter = if !exact {
            active_filter.map(|f| compile_p1(f, true)).transpose()?
        } else {
            None
        };
        let mut p1_sort_exprs: Vec<Arc<CompiledExpr>> = Vec::with_capacity(self.sort.len());
        for &(out_pos, _) in &self.sort {
            p1_sort_exprs.push(compile_p1(&self.outputs[out_pos], false)?);
        }

        // Open Phase-1 batches over minimal columns (+ minimal JSON projections if needed).
        let mut p1_scan = t.scan_filters(&env).clone();
        let mut p1_fetch = p1_cols.clone();
        let mut p1_sources = Vec::with_capacity(p1_projs.len());
        for p in &p1_projs {
            let pos = p1_fetch
                .iter()
                .position(|c| *c == p.column)
                .unwrap_or_else(|| {
                    p1_fetch.push(p.column);
                    p1_fetch.len() - 1
                });
            p1_sources.push(pos);
        }
        let can_spill = storage.create_spill_file().is_some();
        let phase1 = {
            let _spec = can_spill.then(|| rizzdb_core::ctx::SpeculativeGuard::new(env.rc));
            (|| -> Result<Option<(Vec<RowId>, Reservation<'a>)>> {
                let p1_batches: Batches<'_> = match read {
                    Read::Full => {
                        p1_scan.projs = p1_projs;
                        storage.scan(t.table, &p1_cols, &p1_scan)?
                    }
                    Read::Bitmap(scan) if !p1_projs.is_empty() => {
                        match storage.bitmap_scan_with_json(&scan, &p1_cols, &p1_projs) {
                            Err(Error::NotCovered { .. }) => {
                                p1_scan.projs = p1_projs;
                                storage.scan(t.table, &p1_cols, &p1_scan)?
                            }
                            other => Box::new(std::iter::once(other)),
                        }
                    }
                    Read::Rows(ids, _) if !p1_projs.is_empty() => {
                        let mut held_ids = Reservation::new(env.rc);
                        held_ids.grow(ids.len().saturating_mul(std::mem::size_of::<RowId>()))?;
                        crate::storage::rows_by_ids_with_json(
                            storage,
                            t.table,
                            &p1_cols,
                            &p1_projs,
                            ids,
                            Some(held_ids),
                        )
                    }
                    other => {
                        if p1_projs.is_empty() {
                            Self::read_rows(t, other, &p1_cols, None, &env, storage)?
                        } else {
                            let keep_n = p1_cols.len();
                            let raw = Self::read_rows(t, other, &p1_fetch, None, &env, storage)?;
                            Box::new(raw.map(move |b| {
                                b.map(|b| {
                                    crate::storage::project_json(b, keep_n, &p1_projs, &p1_sources)
                                })
                            }))
                        }
                    }
                };

                let orders: Arc<[Order]> = self.sort.iter().map(|&(_, o)| o).collect();
                let mut heap: std::collections::BinaryHeap<LateTopEntry> =
                    std::collections::BinaryHeap::with_capacity(k.min(256));
                let mut held = Reservation::new(env.rc);
                let mut next_seq = 0u64;

                for batch in charged(p1_batches, env.rc) {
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
                    let (filtered_rb, filtered_ids) = match p1_filter.as_deref() {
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
                    let mut sort_cols: Vec<Column> = Vec::with_capacity(p1_sort_exprs.len());
                    for expr in &p1_sort_exprs {
                        sort_cols.push(eval_column(expr, &filtered_rb, &env)?);
                    }
                    for (i, &row_id) in filtered_ids.iter().enumerate() {
                        let seq = next_seq;
                        next_seq += 1;
                        if heap.len() == k {
                            let worst = heap.peek().expect("heap non-empty");
                            let mut better = false;
                            for (col, (w_val, &ord)) in
                                sort_cols.iter().zip(worst.keys.iter().zip(orders.iter()))
                            {
                                match cmp_order(&col.get(i), w_val, ord) {
                                    Ordering::Less => {
                                        better = true;
                                        break;
                                    }
                                    Ordering::Greater => break,
                                    Ordering::Equal => {}
                                }
                            }
                            if !better {
                                continue;
                            }
                        }
                        let keys: Vec<Value> = sort_cols.iter().map(|c| c.get(i)).collect();
                        let entry_bytes =
                            64usize.saturating_add(keys.iter().map(value_bytes).sum::<usize>());
                        if heap.len() < k {
                            if !held.try_grow(entry_bytes)? {
                                return Ok(None);
                            }
                            heap.push(LateTopEntry {
                                keys,
                                seq,
                                row_id,
                                orders: Arc::clone(&orders),
                                bytes: entry_bytes,
                            });
                        } else {
                            let popped = heap.pop().expect("heap non-empty");
                            if entry_bytes > popped.bytes {
                                if !held.try_grow(entry_bytes - popped.bytes)? {
                                    return Ok(None);
                                }
                            } else if popped.bytes > entry_bytes {
                                held.shrink(popped.bytes - entry_bytes);
                            }
                            heap.push(LateTopEntry {
                                keys,
                                seq,
                                row_id,
                                orders: Arc::clone(&orders),
                                bytes: entry_bytes,
                            });
                        }
                    }
                }

                let mut winners = heap.into_vec();
                winners.sort();
                drop(held);
                if winners.len() <= offset {
                    return Ok(Some((Vec::new(), Reservation::new(env.rc))));
                }
                let order: Vec<RowId> =
                    winners.into_iter().skip(offset).map(|e| e.row_id).collect();
                let mut order_held = Reservation::new(env.rc);
                order_held.grow(order.len().saturating_mul(std::mem::size_of::<RowId>()))?;
                Ok(Some((order, order_held)))
            })()
        };
        let (order, order_held) = match phase1 {
            Ok(Some(pair)) => pair,
            Ok(None) => return Ok(None),
            Err(Error::MemoryBudgetExceeded { .. }) if can_spill => return Ok(None),
            Err(e) => return Err(e),
        };
        if order.is_empty() {
            return Ok(Some(Box::new(std::iter::empty())));
        }
        let compiled = self.compiled_for(&env, true)?;
        let mut iter = LateMaterializeIter::new(self, t, compiled, env, storage, order, order_held);
        let prime_res = {
            let _spec = can_spill.then(|| rizzdb_core::ctx::SpeculativeGuard::new(env.rc));
            iter.prime_first_batch()
        };
        match prime_res {
            Ok(()) => Ok(Some(Box::new(iter))),
            Err(Error::MemoryBudgetExceeded { .. }) if can_spill => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Two-phase late materialization for `ORDER BY bm25(...) DESC, <tie_keys...> LIMIT k`.
    ///
    /// Evaluates the BM25 Top-K candidate page (with ties) from the FTS index, keeps all rows
    /// strictly above the k-th cutoff score, resolves the tied cutoff group by fetching only the
    /// tie-breaker sort columns into a bounded heap of size `k - strict.len()`, and then fetches
    /// full payload columns strictly for the `<= k` winning `RowId`s.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_late_fts_top_k_ties<'a>(
        &'a self,
        t: &'a TableSource,
        f: &'a Fts,
        offset: usize,
        k: usize,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Option<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>>> {
        let base_cols = t.columns.len();
        let proj_end = base_cols + t.scan.projs.len();
        let tie_sort = &self.sort[1..];
        let mut tie_slots: Vec<usize> = Vec::new();
        for &(out_pos, _) in tie_sort {
            collect_slots(&self.outputs[out_pos], &mut tie_slots);
        }
        tie_slots.sort_unstable();
        tie_slots.dedup();
        if tie_slots.iter().any(|&s| s >= proj_end) {
            return Ok(None);
        }
        let mut p1_col_slots: Vec<usize> = Vec::new();
        let mut p1_proj_slots: Vec<usize> = Vec::new();
        for &s in &tie_slots {
            if s < base_cols {
                p1_col_slots.push(s);
            } else {
                p1_proj_slots.push(s - base_cols);
            }
        }
        let skipped_cols = base_cols.saturating_sub(p1_col_slots.len());
        let skips_var_col = (0..base_cols)
            .filter(|i| !p1_col_slots.contains(i))
            .any(|i| {
                matches!(
                    t.def.columns[t.columns[i].index()].data_type,
                    DataType::Text | DataType::Json | DataType::Bytes | DataType::Array(_)
                )
            });
        let skips_projs = p1_proj_slots.len() < t.scan.projs.len();
        if !(skips_projs || skipped_cols >= 2 || skips_var_col) {
            return Ok(None);
        }

        let can_spill = storage.create_spill_file().is_some();
        let phase1: Result<Option<Vec<RowId>>> = {
            let _spec = can_spill.then(|| rizzdb_core::ctx::SpeculativeGuard::new(env.rc));
            (|| -> Result<Option<Vec<RowId>>> {
                let target = t.target(t.projected_cols(), false);
                let (within_top_k, top_k_empty) = if f.non_fts_facts.conjuncts > 0 {
                    let indexes = storage.indexes_of(t.table);
                    match crate::access::exact_bitmap_filter_rows(
                        &f.non_fts_facts,
                        &target,
                        &indexes,
                        &env,
                        storage,
                    )? {
                        Some(Ok(c)) => (Some(c), false),
                        Some(Err(())) => (None, true),
                        None => (None, false),
                    }
                } else {
                    (None, false)
                };
                let Some(page) = fts::rank_top_k_page(
                    f,
                    t.table,
                    &t.def,
                    within_top_k.as_ref(),
                    top_k_empty,
                    &env,
                    storage,
                )?
                else {
                    return Ok(None);
                };

                let mut seen = rizzdb_txn::Candidates::new();
                let mut deduped: Vec<(RowId, f32)> = Vec::with_capacity(page.len());
                for (id, score) in page {
                    if seen.insert(id.sequence) {
                        deduped.push((id, score));
                    }
                }
                if deduped.is_empty() {
                    return Ok(Some(Vec::new()));
                }

                let mut winners: Vec<RowId> = Vec::with_capacity(k.min(deduped.len()));
                if deduped.len() <= k {
                    winners.extend(deduped.into_iter().map(|(id, _)| id));
                } else {
                    let cutoff = deduped[k - 1].1;
                    let cutoff_bits = cutoff.to_bits();
                    let mut tied_ids: Vec<RowId> = Vec::new();
                    for (id, score) in deduped {
                        if score.to_bits() == cutoff_bits {
                            tied_ids.push(id);
                        } else if score > cutoff {
                            winners.push(id);
                        }
                    }
                    let need = k.saturating_sub(winners.len());
                    if need > 0 {
                        if tied_ids.len() <= need
                            || (p1_col_slots.is_empty() && p1_proj_slots.is_empty())
                        {
                            winners.extend(tied_ids.into_iter().take(need));
                        } else {
                            tied_ids.sort_unstable();
                            let p1_cols: Vec<ColumnId> =
                                p1_col_slots.iter().map(|&i| t.columns[i]).collect();
                            let p1_projs: Vec<rizzdb_core::JsonPathProj> = p1_proj_slots
                                .iter()
                                .map(|&i| t.scan.projs[i].clone())
                                .collect();
                            let mut slot_map: std::collections::HashMap<usize, usize> =
                                std::collections::HashMap::with_capacity(tie_slots.len());
                            for (compact, &orig) in p1_col_slots.iter().enumerate() {
                                slot_map.insert(orig, compact);
                            }
                            for (j, &proj_i) in p1_proj_slots.iter().enumerate() {
                                slot_map.insert(base_cols + proj_i, p1_cols.len() + j);
                            }
                            let mut p1_sort_exprs: Vec<Arc<CompiledExpr>> =
                                Vec::with_capacity(tie_sort.len());
                            for &(out_pos, _) in tie_sort {
                                let mut e = self.outputs[out_pos].clone();
                                remap_slot_map(&mut e, &slot_map);
                                bind_params(&mut e, Some(env.params))?;
                                let compiled =
                                    compile_typed_expr(&e).ok_or_else(|| Error::InvalidQuery {
                                        message: "expression outside the evaluator".into(),
                                    })?;
                                p1_sort_exprs.push(Arc::new(compiled));
                            }
                            let mut held_ids = Reservation::new(env.rc);
                            held_ids.grow(
                                tied_ids.len().saturating_mul(std::mem::size_of::<RowId>()),
                            )?;
                            let p1_batches: Batches<'_> = if p1_projs.is_empty() {
                                crate::storage::rows_by_ids(
                                    storage,
                                    t.table,
                                    &p1_cols,
                                    tied_ids,
                                    Some(held_ids),
                                )
                            } else {
                                crate::storage::rows_by_ids_with_json(
                                    storage,
                                    t.table,
                                    &p1_cols,
                                    &p1_projs,
                                    tied_ids,
                                    Some(held_ids),
                                )
                            };
                            let orders: Arc<[Order]> = tie_sort.iter().map(|&(_, o)| o).collect();
                            let mut heap: std::collections::BinaryHeap<LateTopEntry> =
                                std::collections::BinaryHeap::with_capacity(need.min(256));
                            let mut held = Reservation::new(env.rc);
                            let mut next_seq = 0u64;
                            for batch in charged(p1_batches, env.rc) {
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
                                let mut sort_cols: Vec<Column> =
                                    Vec::with_capacity(p1_sort_exprs.len());
                                for expr in &p1_sort_exprs {
                                    sort_cols.push(eval_column(expr, &input_rb, &env)?);
                                }
                                for (i, &row_id) in row_ids.iter().enumerate() {
                                    let seq = next_seq;
                                    next_seq += 1;
                                    if heap.len() == need {
                                        let worst = heap.peek().expect("heap non-empty");
                                        let mut better = false;
                                        for (col, (w_val, &ord)) in sort_cols
                                            .iter()
                                            .zip(worst.keys.iter().zip(orders.iter()))
                                        {
                                            match cmp_order(&col.get(i), w_val, ord) {
                                                Ordering::Less => {
                                                    better = true;
                                                    break;
                                                }
                                                Ordering::Greater => break,
                                                Ordering::Equal => {}
                                            }
                                        }
                                        if !better {
                                            continue;
                                        }
                                    }
                                    let keys: Vec<Value> =
                                        sort_cols.iter().map(|c| c.get(i)).collect();
                                    let entry_bytes = 64usize.saturating_add(
                                        keys.iter().map(value_bytes).sum::<usize>(),
                                    );
                                    if heap.len() < need {
                                        if !held.try_grow(entry_bytes)? {
                                            return Ok(None);
                                        }
                                        heap.push(LateTopEntry {
                                            keys,
                                            seq,
                                            row_id,
                                            orders: Arc::clone(&orders),
                                            bytes: entry_bytes,
                                        });
                                    } else {
                                        let old_bytes = heap.peek().expect("heap non-empty").bytes;
                                        if entry_bytes > old_bytes
                                            && !held.try_grow(entry_bytes - old_bytes)?
                                        {
                                            return Ok(None);
                                        }
                                        let _ = heap.pop();
                                        if old_bytes > entry_bytes {
                                            held.shrink(old_bytes - entry_bytes);
                                        }
                                        heap.push(LateTopEntry {
                                            keys,
                                            seq,
                                            row_id,
                                            orders: Arc::clone(&orders),
                                            bytes: entry_bytes,
                                        });
                                    }
                                }
                            }
                            winners.extend(heap.into_iter().map(|e| e.row_id));
                        }
                    }
                }
                Ok(Some(winners))
            })()
        };
        let mut winners = match phase1 {
            Ok(Some(w)) => w,
            Ok(None) => return Ok(None),
            Err(Error::MemoryBudgetExceeded { .. }) if can_spill => return Ok(None),
            Err(e) => return Err(e),
        };

        if winners.is_empty() {
            return Ok(Some(Box::new(std::iter::empty())));
        }
        winners.sort_unstable();
        let fetch_cols: &[ColumnId] = if t.scan.projs.is_empty() {
            &t.columns
        } else {
            &t.fetch
        };
        let phase2 = {
            let _spec = can_spill.then(|| rizzdb_core::ctx::SpeculativeGuard::new(env.rc));
            (|| -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
                let batch = storage.rows_by_id(t.table, &winners, fetch_cols)?;
                self.finish_fts_stop_batches(t, f, vec![batch], offset, k, env, storage)
            })()
        };
        match phase2 {
            Ok(iter) => Ok(Some(iter)),
            Err(Error::MemoryBudgetExceeded { .. }) if can_spill => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Finishes an FTS `Read::Stop` fast path by decorating only the `<= k` returned rows with
    /// `fts::decorate_batch` (avoiding BM25 scoring of all FTS matches), sorting for ties /
    /// multi-range inputs, and applying `offset` + `limit`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn finish_fts_stop_batches<'a>(
        &'a self,
        t: &'a TableSource,
        f: &'a Fts,
        batches: Vec<Batch>,
        offset: usize,
        k: usize,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let mut decorated = Vec::with_capacity(batches.len());
        for mut b in batches {
            if b.row_ids.is_empty() {
                continue;
            }
            if !t.scan.projs.is_empty() {
                b = crate::storage::project_json(b, t.columns.len(), &t.scan.projs, &t.sources);
            }
            let b = fts::decorate_batch(f, t.table, &t.def, b, &env, storage)?;
            decorated.push(Ok(b));
        }
        let input = Input::Table(charged(Box::new(decorated.into_iter()), env.rc));
        let compiled = self.compiled_for(&env, true)?;
        let rows = Rows {
            visible: self.visible,
            distinct: self.distinct,
            compiled,
            env,
            storage,
            input,
            seen: HashSet::new(),
            held: Reservation::new(env.rc),
            max_batch_bytes: 0,
            spilled: None,
        };
        let sorted = Sorted::new(rows, self, Some(k), storage)?;
        let limit = k.saturating_sub(offset);
        Ok(Box::new(Emit {
            rows: Box::new(sorted),
            skip: offset,
            left: Some(limit),
            types: &self.types[..self.visible],
        }))
    }
}
