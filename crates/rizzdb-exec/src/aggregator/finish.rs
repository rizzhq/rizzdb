//! Row-selected folding, kernel merge, sparse-group emission, and `Aggregator::finish`.

use super::*;

impl<'q> Aggregator<'q> {
    /// Today's per-row fold of the selected `rows` of `batch` (the kernel's oracle).
    #[doc(hidden)]
    pub fn fold_rows(&mut self, layout: &Layout<'_>, batch: &Batch, rows: &[usize]) {
        let q = self.q;
        // Every row of the batch into the one group of a query without GROUP BY: the columns
        // folded in place.
        let whole = q.group_by.is_empty() && !rows.is_empty() && rows.len() == batch.len();
        let group_of: Vec<u32> = if whole {
            self.counts[0] += rows.len();
            Vec::new()
        } else if q.group_by.is_empty() {
            vec![0; rows.len()]
        } else {
            let columns: Vec<&Column> = q
                .group_by
                .iter()
                .map(|c| layout.column(batch, *c))
                .collect();
            match self.dict_group_of(&columns, rows) {
                Some(group_of) => group_of,
                None if self.direct => {
                    let group_of = self.groups_by_hash(&columns, rows);
                    // Few groups in all: the next batch is grouped on its own again.
                    self.direct = self.counts.len() * 4 > rows.len();
                    group_of
                }
                None => {
                    let (firsts, local) =
                        match crate::kernels::group_firsts(&columns, rows, self.mem.resources()) {
                            Ok(pair) => pair,
                            Err(e) => {
                                self.mem.record_refusal(e);
                                return;
                            }
                        };
                    self.direct = rows.len() >= 64 && firsts.len() * 4 > rows.len();
                    let global: Vec<u32> = firsts
                        .iter()
                        .map(|r| self.group_index_at(&columns, *r))
                        .collect();
                    local.iter().map(|l| global[*l as usize]).collect()
                }
            }
        };
        for g in &group_of {
            self.counts[*g as usize] += 1;
        }
        for (a, agg) in q.aggs.iter().enumerate() {
            let Some(c) = agg.column else {
                continue; // COUNT(*): the counts
            };
            let src = layout.column(batch, c);
            match agg.func {
                AggFunc::Min | AggFunc::Max => {
                    let is_min = agg.func == AggFunc::Min;
                    if !(whole && self.extremes[a].accumulate_all(src, is_min)) {
                        // Any other column (a text) row by row, each into group 0.
                        let zeros;
                        let groups = if group_of.len() == rows.len() {
                            &group_of
                        } else {
                            zeros = vec![0; rows.len()];
                            &zeros
                        };
                        self.extremes[a].accumulate(src, rows, groups, is_min, self.mem);
                    }
                }
                AggFunc::Count | AggFunc::Sum | AggFunc::Avg if whole => {
                    crate::kernels::accumulate_all(src, &mut self.sums[a][0]);
                }
                AggFunc::CountDistinct | AggFunc::SumDistinct | AggFunc::AvgDistinct if whole => {
                    let (rows, group_of) = self.distinct[a].first_rows_whole(src, self.mem);
                    accumulate(src, &rows, &group_of, &mut self.sums[a]);
                }
                AggFunc::CountDistinct | AggFunc::SumDistinct | AggFunc::AvgDistinct => {
                    let (rows, group_of) =
                        self.distinct[a].first_rows(src, rows, &group_of, self.mem);
                    accumulate(src, &rows, &group_of, &mut self.sums[a]);
                }
                AggFunc::Count | AggFunc::Sum | AggFunc::Avg => {
                    accumulate(src, rows, &group_of, &mut self.sums[a]);
                }
                AggFunc::BoolAnd
                | AggFunc::BoolOr
                | AggFunc::ArrayAgg
                | AggFunc::ArrayAggDistinct
                | AggFunc::StringAgg
                | AggFunc::StringAggDistinct
                | AggFunc::JsonbAgg
                | AggFunc::JsonbAggDistinct
                | AggFunc::JsonbObjectAgg
                | AggFunc::StddevSamp
                | AggFunc::StddevSampDistinct
                | AggFunc::StddevPop
                | AggFunc::StddevPopDistinct
                | AggFunc::VarSamp
                | AggFunc::VarSampDistinct
                | AggFunc::VarPop
                | AggFunc::VarPopDistinct
                | AggFunc::PercentileCont
                | AggFunc::PercentileDisc => {}
            }
        }
    }

    /// The groups of `rows` for one key column of dictionary codes without strings outside
    /// its dictionary: each code's group from the table kept across the batches of one
    /// dictionary ([`DenseGroups::Dict`]), found through the key index at its first row. `None`
    /// for any other key.
    pub(super) fn dict_group_of(
        &mut self,
        columns: &[&Column],
        rows: &[usize],
    ) -> Option<Vec<u32>> {
        let [col] = columns else {
            return None;
        };
        let ColumnVec::Dict(d) = col.data() else {
            return None;
        };
        if !d.extra().is_empty() {
            return None;
        }
        let mut groups = self.take_dict_groups(&d.dict);
        let mut null = None;
        let mut group_of = Vec::with_capacity(rows.len());
        // Every row (the rows ascend) of a column without a NULL: the codes in place.
        if rows.len() == d.codes.len() && crate::kernels::all_valid(col.validity()) {
            for code in &d.codes {
                let code = *code as usize;
                if groups[code] == u32::MAX {
                    groups[code] = self.group_index(vec![Value::Text(d.dict[code].clone())]);
                }
                group_of.push(groups[code]);
            }
            self.set_dense(DenseGroups::Dict(d.dict.clone(), groups));
            return Some(group_of);
        }
        for &r in rows {
            let g = if col.validity()[r] {
                let code = d.codes[r] as usize;
                if groups[code] == u32::MAX {
                    groups[code] = self.group_index(vec![Value::Text(d.dict[code].clone())]);
                }
                groups[code]
            } else {
                match null {
                    Some(g) => g,
                    None => *null.insert(self.group_index(vec![Value::Null])),
                }
            };
            group_of.push(g);
        }
        self.set_dense(DenseGroups::Dict(d.dict.clone(), groups));
        Some(group_of)
    }

    /// Adds the kernel's slots to their groups (each typed key becomes a `Value` once, here).
    pub(super) fn merge_kernel(&mut self) {
        let kernel = match self.kernel.take() {
            Some(kernel) => {
                let totals = kernel.totals();
                let charged = kernel.charged_bytes();
                drop(kernel);
                self.mem.release(charged);
                totals
            }
            None => Vec::new(),
        };
        let sparse = std::mem::take(&mut self.sparse);
        if self.q.group_by.is_empty() || !self.counts.is_empty() {
            let sparse_charged = sparse.charged();
            self.merge_totals(kernel);
            let sparse_totals = sparse.totals();
            self.mem.release(sparse_charged);
            self.merge_totals(sparse_totals);
            return;
        }
        let sparse_len = match &sparse {
            SparseGroups::Empty => 0,
            SparseGroups::Zero { len, .. }
            | SparseGroups::One { len, .. }
            | SparseGroups::Two { len, .. } => *len,
            SparseGroups::Many { keys, .. } => keys.len(),
        };
        let sparse_charged = sparse.charged();
        let n = kernel.len() + sparse_len;
        let target = n.saturating_mul(crate::meter::GROUP_BYTES);
        if target > sparse_charged {
            self.mem.charge(target - sparse_charged);
        } else if sparse_charged > target {
            self.mem.release(sparse_charged - target);
        }
        if self.mem.check().is_err() {
            return;
        }
        if n > 0 {
            self.keys[0] = Column::with_capacity(self.q.output[0].1, n);
            // alloc-bounded: pre-charged and checked via self.mem above
            self.counts.reserve(n);
            for (s, agg) in self.sums.iter_mut().zip(&self.q.aggs) {
                if agg.column.is_some() {
                    // alloc-bounded: pre-charged and checked via self.mem above
                    s.reserve(n);
                }
            }
        }
        let mut kernel = kernel.into_iter().peekable();
        match sparse {
            SparseGroups::Empty => {}
            SparseGroups::Zero { mut slots, .. } => {
                slots.retain(|s| s.rows > 0);
                slots.sort_unstable_by_key(|s| s.key);
                for s in slots {
                    while let Some(t) = kernel.next_if(|t| t.key < s.key) {
                        self.push_group(t.key, t.rows, |a| t.sums[a]);
                    }
                    let extra_rows = kernel.next_if(|t| t.key == s.key).map_or(0, |t| t.rows);
                    self.push_group(s.key, s.rows + extra_rows, |_| 0);
                }
            }
            SparseGroups::One { mut slots, .. } => {
                slots.retain(|s| s.rows > 0);
                slots.sort_unstable_by_key(|s| s.key);
                for s in slots {
                    while let Some(t) = kernel.next_if(|t| t.key < s.key) {
                        self.push_group(t.key, t.rows, |a| t.sums[a]);
                    }
                    let both = kernel.next_if(|t| t.key == s.key);
                    let (extra_rows, extra_sum) = match &both {
                        Some(t) => (t.rows, t.sums[0]),
                        None => (0, 0),
                    };
                    self.push_group(s.key, s.rows + extra_rows, |_| s.sum + extra_sum);
                }
            }
            SparseGroups::Two { mut slots, .. } => {
                slots.retain(|s| s.rows > 0);
                slots.sort_unstable_by_key(|s| s.key);
                for s in slots {
                    while let Some(t) = kernel.next_if(|t| t.key < s.key) {
                        self.push_group(t.key, t.rows, |a| t.sums[a]);
                    }
                    let both = kernel.next_if(|t| t.key == s.key);
                    let (extra_rows, extra0, extra1) = match &both {
                        Some(t) => (t.rows, t.sums[0], t.sums[1]),
                        None => (0, 0, 0),
                    };
                    let totals = [s.sums[0] + extra0, s.sums[1] + extra1];
                    self.push_group(s.key, s.rows + extra_rows, |a| totals[a]);
                }
            }
            SparseGroups::Many {
                keys, rows, sums, ..
            } => {
                let mut order: Vec<u32> = (0..u32::try_from(keys.len()).expect("fits")).collect();
                order.sort_unstable_by_key(|s| keys[*s as usize]);
                for slot in order {
                    let slot = slot as usize;
                    let key = keys[slot];
                    while let Some(t) = kernel.next_if(|t| t.key < key) {
                        self.push_group(t.key, t.rows, |a| t.sums[a]);
                    }
                    let both = kernel.next_if(|t| t.key == key);
                    let (krows, more) = match &both {
                        Some(t) => (t.rows, Some(&t.sums)),
                        None => (0, None),
                    };
                    self.push_group(key, rows[slot] + krows, |a| {
                        sums[a][slot] + more.map_or(0, |m| m[a])
                    });
                }
            }
        }
        for t in kernel {
            self.push_group(t.key, t.rows, |a| t.sums[a]);
        }
    }

    /// A new group of key `key` with `rows` rows and the summed aggregates' sums `sum_at`
    /// (by kernel order), without the key index: only for the last groups made
    /// ([`Aggregator::merge_kernel`]), distinct keys.
    pub(super) fn push_group(&mut self, key: i64, rows: u64, sum_at: impl Fn(usize) -> i128) {
        let q = self.q;
        crate::kernels::count_group_keys(1);
        push_int_key(&mut self.keys[0], key);
        self.counts
            .push(usize::try_from(rows).expect("rows fit usize"));
        let rows = i64::try_from(rows).expect("rows fit i64");
        let mut summed = 0;
        for (a, agg) in q.aggs.iter().enumerate() {
            if agg.column.is_some() {
                let mut s = Sums {
                    non_null: rows,
                    ..Sums::default()
                };
                if matches!(agg.func, AggFunc::Sum | AggFunc::Avg) {
                    s.add_i128_only(sum_at(summed));
                    summed += 1;
                }
                self.sums[a].push(s);
            }
        }
    }

    /// Adds kernel slot totals to their groups (at `finish`, and at a re-base's flush).
    pub(super) fn merge_totals(&mut self, totals: Vec<SlotTotals>) {
        let q = self.q;
        for t in totals {
            let g = if q.group_by.is_empty() {
                0
            } else {
                let key = int_key_value(q.output[0].1, t.key);
                self.group_index(vec![key])
            } as usize;
            let rows = i64::try_from(t.rows).expect("rows fit i64");
            self.counts[g] += usize::try_from(t.rows).expect("rows fit usize");
            let mut summed = t.sums.iter();
            for (a, agg) in q.aggs.iter().enumerate() {
                if agg.column.is_none() {
                    continue;
                }
                let s = &mut self.sums[a][g];
                s.non_null += rows;
                if matches!(agg.func, AggFunc::Sum | AggFunc::Avg) {
                    s.add_i128_only(*summed.next().expect("a summed aggregate"));
                }
            }
        }
    }

    /// Builds output columns directly from any non-empty [`SparseGroups`] variant
    /// (folding any remaining kernel slots into it) without allocating intermediate `counts` /
    /// `sums` tables or sorting keys ahead of `top_rows_by` / `order_rows`.
    pub(super) fn finish_sparse_columns(&mut self) -> Result<(Vec<Column>, usize)> {
        let q = self.q;
        let kernel = match self.kernel.take() {
            Some(kernel) => {
                let totals = kernel.totals();
                let charged = kernel.charged_bytes();
                drop(kernel);
                self.mem.release(charged);
                totals
            }
            None => Vec::new(),
        };
        let sparse = std::mem::take(&mut self.sparse);
        let out_bytes_for = |n: usize| -> usize {
            n.saturating_mul(8usize.saturating_add(q.aggs.len().saturating_mul(16)))
        };
        match sparse {
            SparseGroups::Zero {
                mut slots,
                mut len,
                mut charged,
            } => {
                for t in kernel {
                    if !SparseGroups::merge_zero(
                        self.mem,
                        &mut slots,
                        &mut len,
                        &mut charged,
                        t.key,
                        t.rows,
                    ) {
                        self.mem.check()?;
                    }
                }
                slots.retain(|s| s.rows > 0);
                let n = slots.len();
                debug_assert_eq!(n, len);
                crate::kernels::count_group_keys(n);
                let out_bytes = out_bytes_for(n);
                if !self.mem.try_charge(out_bytes) {
                    self.mem.check()?;
                }
                let mut columns = Vec::with_capacity(q.output.len());
                let mut key_col = Column::with_capacity(q.output[0].1, n);
                for s in &slots {
                    push_int_key(&mut key_col, s.key);
                }
                columns.push(key_col);
                for (a, agg) in q.aggs.iter().enumerate() {
                    debug_assert_eq!(agg.func, AggFunc::Count);
                    let col = int_column(
                        slots
                            .iter()
                            .map(|s| i64::try_from(s.rows).expect("fits"))
                            .collect(),
                        vec![true; n],
                    );
                    debug_assert_eq!(col.data_type(), q.output[1 + a].1);
                    columns.push(col);
                }
                drop(slots);
                SparseGroups::release_to(self.mem, &mut charged, 0);
                Ok((columns, n))
            }
            SparseGroups::One {
                mut slots,
                mut len,
                mut charged,
            } => {
                for t in kernel {
                    if !SparseGroups::merge_one(
                        self.mem,
                        &mut slots,
                        &mut len,
                        &mut charged,
                        t.key,
                        t.rows,
                        t.sums[0],
                    ) {
                        self.mem.check()?;
                    }
                }
                slots.retain(|s| s.rows > 0);
                let n = slots.len();
                debug_assert_eq!(n, len);
                crate::kernels::count_group_keys(n);
                let out_bytes = out_bytes_for(n);
                if !self.mem.try_charge(out_bytes) {
                    self.mem.check()?;
                }
                let mut columns = Vec::with_capacity(q.output.len());
                let mut key_col = Column::with_capacity(q.output[0].1, n);
                for s in &slots {
                    push_int_key(&mut key_col, s.key);
                }
                columns.push(key_col);
                for (a, agg) in q.aggs.iter().enumerate() {
                    let out_type = q.output[1 + a].1;
                    let col = match agg.func {
                        AggFunc::Count => int_column(
                            slots
                                .iter()
                                .map(|s| i64::try_from(s.rows).expect("fits"))
                                .collect(),
                            vec![true; n],
                        ),
                        AggFunc::Sum if out_type.is_decimal() => {
                            let mut col = Column::with_capacity(out_type, n);
                            for s in &slots {
                                col.push(&out_type.sum_finish(s.sum)?);
                            }
                            col
                        }
                        AggFunc::Sum if agg.input.is_integer() => {
                            let mut vals = Vec::with_capacity(n);
                            for s in &slots {
                                vals.push(
                                    i64::try_from(s.sum)
                                        .map_err(|_| rizzdb_core::Error::NumericOverflow)?,
                                );
                            }
                            int_column(vals, vec![true; n])
                        }
                        AggFunc::Sum => {
                            let mut col = Column::with_capacity(out_type, n);
                            for s in &slots {
                                col.push(&agg.input.sum_finish(s.sum)?);
                            }
                            col
                        }
                        AggFunc::Avg => agg
                            .input
                            .avg_finish_column_i128(slots.iter().map(|s| (s.sum, s.rows)))?,
                        _ => unreachable!("only COUNT/SUM/AVG run on the sparse path"),
                    };
                    debug_assert_eq!(col.data_type().kind(), out_type.kind());
                    columns.push(col);
                }
                drop(slots);
                SparseGroups::release_to(self.mem, &mut charged, 0);
                Ok((columns, n))
            }
            SparseGroups::Two {
                mut slots,
                mut len,
                mut charged,
            } => {
                for t in kernel {
                    if !SparseGroups::merge_two(
                        self.mem,
                        &mut slots,
                        &mut len,
                        &mut charged,
                        t.key,
                        t.rows,
                        t.sums[0],
                        t.sums[1],
                    ) {
                        self.mem.check()?;
                    }
                }
                slots.retain(|s| s.rows > 0);
                let n = slots.len();
                debug_assert_eq!(n, len);
                crate::kernels::count_group_keys(n);
                let out_bytes = out_bytes_for(n);
                if !self.mem.try_charge(out_bytes) {
                    self.mem.check()?;
                }
                let mut columns = Vec::with_capacity(q.output.len());
                let mut key_col = Column::with_capacity(q.output[0].1, n);
                for s in &slots {
                    push_int_key(&mut key_col, s.key);
                }
                columns.push(key_col);
                let mut summed = 0usize;
                for (a, agg) in q.aggs.iter().enumerate() {
                    let out_type = q.output[1 + a].1;
                    let col = match agg.func {
                        AggFunc::Count => int_column(
                            slots
                                .iter()
                                .map(|s| i64::try_from(s.rows).expect("fits"))
                                .collect(),
                            vec![true; n],
                        ),
                        AggFunc::Sum if out_type.is_decimal() => {
                            let si = summed;
                            summed += 1;
                            let mut col = Column::with_capacity(out_type, n);
                            for s in &slots {
                                col.push(&out_type.sum_finish(s.sums[si])?);
                            }
                            col
                        }
                        AggFunc::Sum if agg.input.is_integer() => {
                            let si = summed;
                            summed += 1;
                            let mut vals = Vec::with_capacity(n);
                            for s in &slots {
                                vals.push(
                                    i64::try_from(s.sums[si])
                                        .map_err(|_| rizzdb_core::Error::NumericOverflow)?,
                                );
                            }
                            int_column(vals, vec![true; n])
                        }
                        AggFunc::Sum => {
                            let si = summed;
                            summed += 1;
                            let mut col = Column::with_capacity(out_type, n);
                            for s in &slots {
                                col.push(&agg.input.sum_finish(s.sums[si])?);
                            }
                            col
                        }
                        AggFunc::Avg => {
                            let si = summed;
                            summed += 1;
                            agg.input.avg_finish_column_i128(
                                slots.iter().map(|s| (s.sums[si], s.rows)),
                            )?
                        }
                        _ => unreachable!("only COUNT/SUM/AVG run on the sparse path"),
                    };
                    debug_assert_eq!(col.data_type().kind(), out_type.kind());
                    columns.push(col);
                }
                drop(slots);
                SparseGroups::release_to(self.mem, &mut charged, 0);
                Ok((columns, n))
            }
            SparseGroups::Many {
                mut slot_of,
                mut keys,
                mut rows,
                mut sums,
                mut charged,
            } => {
                let per_group = crate::meter::GROUP_BYTES
                    .max(32usize.saturating_add(sums.len().saturating_mul(16)));
                for t in kernel {
                    let slot = if let Some(&existing) = slot_of.get(&t.key) {
                        existing as usize
                    } else {
                        let next_len = keys.len() + 1;
                        if !SparseGroups::charge_to(
                            self.mem,
                            &mut charged,
                            next_len.saturating_mul(per_group),
                        ) {
                            self.mem.check()?;
                        }
                        let next = u32::try_from(keys.len()).expect("groups fit in u32");
                        slot_of.insert(t.key, next);
                        keys.push(t.key);
                        rows.push(0);
                        for s in sums.iter_mut() {
                            s.push(0);
                        }
                        next as usize
                    };
                    rows[slot] += t.rows;
                    for (s, &v) in sums.iter_mut().zip(&t.sums) {
                        s[slot] += v;
                    }
                }
                drop(slot_of);
                let n = keys.len();
                let vecs_bytes =
                    n.saturating_mul(16usize.saturating_add(sums.len().saturating_mul(16)));
                SparseGroups::release_to(self.mem, &mut charged, vecs_bytes);
                crate::kernels::count_group_keys(n);
                let out_bytes = out_bytes_for(n);
                if !self.mem.try_charge(out_bytes) {
                    self.mem.check()?;
                }
                let mut columns = Vec::with_capacity(q.output.len());
                let mut key_col = Column::with_capacity(q.output[0].1, n);
                for &k in &keys {
                    push_int_key(&mut key_col, k);
                }
                columns.push(key_col);
                let mut summed = 0usize;
                for (a, agg) in q.aggs.iter().enumerate() {
                    let out_type = q.output[1 + a].1;
                    let col = match agg.func {
                        AggFunc::Count => int_column(
                            rows.iter()
                                .map(|&r| i64::try_from(r).expect("fits"))
                                .collect(),
                            vec![true; n],
                        ),
                        AggFunc::Sum if out_type.is_decimal() => {
                            let si = summed;
                            summed += 1;
                            let mut col = Column::with_capacity(out_type, n);
                            for &v in &sums[si] {
                                col.push(&out_type.sum_finish(v)?);
                            }
                            col
                        }
                        AggFunc::Sum if agg.input.is_integer() => {
                            let si = summed;
                            summed += 1;
                            let mut vals = Vec::with_capacity(n);
                            for &v in &sums[si] {
                                vals.push(
                                    i64::try_from(v)
                                        .map_err(|_| rizzdb_core::Error::NumericOverflow)?,
                                );
                            }
                            int_column(vals, vec![true; n])
                        }
                        AggFunc::Sum => {
                            let si = summed;
                            summed += 1;
                            let mut col = Column::with_capacity(out_type, n);
                            for &v in &sums[si] {
                                col.push(&agg.input.sum_finish(v)?);
                            }
                            col
                        }
                        AggFunc::Avg => {
                            let si = summed;
                            summed += 1;
                            agg.input.avg_finish_column_i128(
                                sums[si].iter().zip(&rows).map(|(&v, &r)| (v, r)),
                            )?
                        }
                        _ => unreachable!("only COUNT/SUM/AVG run on the sparse path"),
                    };
                    debug_assert_eq!(col.data_type().kind(), out_type.kind());
                    columns.push(col);
                }
                drop(keys);
                drop(rows);
                drop(sums);
                SparseGroups::release_to(self.mem, &mut charged, 0);
                Ok((columns, n))
            }
            SparseGroups::Empty => unreachable!("finish_sparse_columns called only when non-empty"),
        }
    }

    /// The output: groups in key order, then `ORDER BY` and `LIMIT`; one slot per group.
    pub fn finish(mut self) -> Result<(Option<ResultBatch>, Moves)> {
        self.mem.check()?;
        // Release lookup caches before finalizing output columns so they never count alongside
        // output buffers (`ADR-0080`).
        self.set_dense(DenseGroups::None);
        for k in 0..self.code_texts.len() {
            self.set_code_texts(k, None);
        }
        let q = self.q;
        let (columns, n) = if self.counts.is_empty()
            && !q.group_by.is_empty()
            && !matches!(self.sparse, SparseGroups::Empty)
        {
            self.finish_sparse_columns()?
        } else {
            self.merge_kernel();
            self.mem.check()?;
            let n = self.counts.len();
            // Output columns in output order: group keys (per group, not per row), then aggregates.
            let mut columns: Vec<Column> = Vec::with_capacity(q.output.len());
            columns.append(&mut self.keys);
            for (a, (agg, ext)) in q.aggs.iter().zip(self.extremes).enumerate() {
                let out_type = q.output[q.group_by.len() + a].1;
                let col = match (agg.func, agg.column) {
                    (AggFunc::Count, None) => int_column(
                        self.counts
                            .iter()
                            .map(|c| i64::try_from(*c).expect("fits"))
                            .collect(),
                        vec![true; n],
                    ),
                    (AggFunc::Min | AggFunc::Max, Some(_)) => ext.into_column(out_type),
                    (func, Some(_)) => {
                        // A distinct aggregate's sums hold each value's first row only.
                        let func = func.plain().0;
                        let sums = &self.sums[a];
                        // NULL when no input was non-NULL (SUM/AVG); COUNT is never NULL.
                        let some: Vec<bool> = sums.iter().map(|s| s.non_null > 0).collect();
                        match func {
                            AggFunc::Count => {
                                int_column(sums.iter().map(|s| s.non_null).collect(), vec![true; n])
                            }
                            // docs/internals/sql-and-types.md / ADR-0058: integer inputs (`Int16`, `Int32`, `Int64`)
                            // sum exactly in `i128` and finish as `Int64` with checked overflow
                            // (or `Decimal(38, 0)` when widened for partial `AVG` pre-aggregation).
                            AggFunc::Sum if agg.input.is_integer() => {
                                let mut col = Column::with_capacity(out_type, n);
                                for s in sums {
                                    if s.non_null == 0 {
                                        col.push_null();
                                    } else {
                                        let sum = s
                                            .exact_i128()
                                            .ok_or(rizzdb_core::Error::NumericOverflow)?;
                                        if out_type.is_decimal() {
                                            col.push(&out_type.sum_finish(sum)?);
                                        } else {
                                            let x = i64::try_from(sum)
                                                .map_err(|_| rizzdb_core::Error::NumericOverflow)?;
                                            col.push_i64(x);
                                        }
                                    }
                                }
                                col
                            }
                            AggFunc::Sum
                                if matches!(
                                    agg.input.physical(),
                                    PhysicalType::I64 | PhysicalType::I128
                                ) =>
                            {
                                let mut col = Column::with_capacity(out_type, n);
                                for s in sums {
                                    col.push(&if s.non_null == 0 {
                                        Value::Null
                                    } else {
                                        let sum = s
                                            .exact_i128()
                                            .ok_or(rizzdb_core::Error::NumericOverflow)?;
                                        if out_type.is_decimal() {
                                            out_type.sum_finish(sum)?
                                        } else {
                                            agg.input.sum_finish(sum)?
                                        }
                                    });
                                }
                                col
                            }
                            AggFunc::Sum if agg.input == DataType::Float32 => Column::new(
                                ColumnVec::Float32(
                                    sums.iter()
                                        .map(|s| rizzdb_core::F32::new(s.float32))
                                        .collect(),
                                ),
                                some,
                            ),
                            AggFunc::Sum => float_column(sums.iter().map(|s| s.float), some),
                            // docs/internals/sql-and-types.md: exact 192-bit sum divided once via `select_div_scale`
                            // for `Decimal` and single rounding to `f64` for integer types.
                            AggFunc::Avg
                                if matches!(
                                    agg.input.physical(),
                                    PhysicalType::I16
                                        | PhysicalType::I32
                                        | PhysicalType::I64
                                        | PhysicalType::I128
                                ) =>
                            {
                                agg.input.avg_finish_column_i192(sums.iter().map(|s| {
                                    let valid = s.non_null > 0;
                                    let count = s.non_null.max(1).unsigned_abs();
                                    (s.int_lo, s.int_hi, count, valid)
                                }))?
                            }
                            #[allow(clippy::cast_precision_loss)]
                            AggFunc::Avg => float_column(
                                sums.iter().map(|s| s.float / s.non_null.max(1) as f64),
                                some,
                            ),
                            _ => {
                                unreachable!("MIN and MAX are handled above, DISTINCT is taken off")
                            }
                        }
                    }
                    (_, None) => unreachable!("only COUNT(*) has no column"),
                };
                debug_assert_eq!(col.data_type().kind(), out_type.kind());
                columns.push(col);
            }
            (columns, n)
        };
        // Groups in key order (the order of the keys' values, column by column), then
        // stably by ORDER BY on the outputs. Keys are distinct, so no two compare equal.
        let key_columns = &columns[..q.group_by.len()];
        let by_key = |a: &usize, b: &usize| {
            key_columns
                .iter()
                .map(|col| cmp_slots(col, *a, *b))
                .find(|o| *o != Ordering::Equal)
                .unwrap_or(Ordering::Equal)
        };
        let mut perm: Vec<usize> = (0..n).collect();
        let mut perm = {
            let outputs: Vec<&Column> = columns.iter().collect();
            match q.limit {
                // Select the first `limit` groups of the order (ties in key order), not a
                // sort of every group.
                Some(limit) if limit < n && !q.order_by.is_empty() => {
                    top_rows_by(&outputs, &q.order_by, perm, limit, by_key)
                }
                _ => {
                    perm.sort_unstable_by(by_key);
                    order_rows(&outputs, &q.order_by, perm)
                }
            }
        };
        if let Some(limit) = q.limit {
            perm.truncate(limit);
        }
        let positions: Vec<usize> = (0..columns.len()).collect();
        Ok(emit(columns, n, &positions, &perm))
    }
}
