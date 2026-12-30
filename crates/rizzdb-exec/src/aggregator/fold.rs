//! `Aggregator` group-table insertion and whole-batch vectorized folding fast paths.

use super::*;

impl<'q> Aggregator<'q> {
    /// **Tests only:** folds every row without the typed kernel (the oracle of the kernel).
    #[doc(hidden)]
    pub fn without_kernel(&mut self) {
        self.kernel = None;
    }

    /// The aggregation of `q`, its memory counted on `mem`.
    pub fn new(q: &'q BoundQuery, mem: &'q crate::meter::Meter<'q>) -> Self {
        let mut a = Self {
            q,
            mem,
            table: crate::kernels::GroupTable::new(mem.tracked_resources()),
            direct: false,
            strings: rizzdb_core::FoldSet::with_seed(mem.hash_seed()),
            code_texts: vec![None; q.group_by.len()],
            code_texts_charged: vec![0; q.group_by.len()],
            dense: DenseGroups::None,
            dense_charged: 0,
            group_buf: Vec::new(),
            key_i64_buf: [Vec::new(), Vec::new()],
            sum_i64_bufs: Vec::new(),
            keys: (0..q.group_by.len())
                .map(|k| Column::empty(q.output[k].1))
                .collect(),
            counts: Vec::new(),
            sums: vec![Vec::new(); q.aggs.len()],
            extremes: q
                .aggs
                .iter()
                .map(|agg| Extremes::new(agg.input, agg.func == AggFunc::Min))
                .collect(),
            distinct: q
                .aggs
                .iter()
                .map(|_| Distinct::with_seed(mem.hash_seed()))
                .collect(),
            kernel: None,
            summed: Vec::new(),
            summed_columns: Vec::new(),
            counted_columns: Vec::new(),
            sparse: SparseGroups::default(),
        };
        if q.group_by.is_empty() {
            a.group_index(Vec::new());
        }
        // The kernel's shape: no key or one integer key (`I16`/`I32`/`I64`); `COUNT` of anything,
        // `SUM` and `AVG` of integer inputs (`F64` sums keep today's row order; MIN/MAX use typed `Extremes`).
        let key_ok = match q.group_by.as_slice() {
            [] => true,
            [_] => is_int_physical(q.output[0].1.physical()),
            _ => false,
        };
        let aggs_ok = q.aggs.iter().all(|agg| match (agg.func, agg.column) {
            (AggFunc::Count, _) => true,
            (AggFunc::Sum | AggFunc::Avg, Some(_)) => is_int_physical(agg.input.physical()),
            _ => false,
        });
        if key_ok && aggs_ok {
            a.summed = (0..q.aggs.len())
                .filter(|i| matches!(q.aggs[*i].func, AggFunc::Sum | AggFunc::Avg))
                .collect();
            a.summed_columns = a
                .summed
                .iter()
                .map(|i| q.aggs[*i].column.expect("a summed column"))
                .collect();
            a.sum_i64_bufs = vec![Vec::new(); a.summed_columns.len()];
            a.counted_columns = q.aggs.iter().filter_map(|agg| agg.column).collect();
            a.counted_columns.sort_unstable();
            a.counted_columns.dedup();
            a.kernel = Some(Kernel::new(a.mem, !q.group_by.is_empty(), a.summed.len()));
        }
        a
    }

    /// Installs `next` as `self.dense` and reconciles its backing-table bytes against `self.mem`.
    pub(super) fn set_dense(&mut self, next: DenseGroups) {
        let bytes = next.approx_bytes();
        if bytes > self.dense_charged {
            self.mem.charge(bytes - self.dense_charged);
        } else if self.dense_charged > bytes {
            self.mem.release(self.dense_charged - bytes);
        }
        self.dense_charged = bytes;
        self.dense = next;
    }

    /// Replaces `self.code_texts[k]` and reconciles its backing-table bytes against `self.mem`.
    pub(super) fn set_code_texts(&mut self, k: usize, next: Option<CodeTexts>) {
        let bytes = next.as_ref().map_or(0, CodeTexts::approx_bytes);
        let prev = self.code_texts_charged[k];
        if bytes > prev {
            self.mem.charge(bytes - prev);
        } else if prev > bytes {
            self.mem.release(prev - bytes);
        }
        self.code_texts_charged[k] = bytes;
        self.code_texts[k] = next;
    }

    /// The group with a key of hash `hash` that `is_key` accepts (by the group's slot in
    /// the key columns).
    pub(super) fn find_group(
        &self,
        hash: u64,
        is_key: impl Fn(&[Column], usize) -> bool,
    ) -> Option<u32> {
        self.table.find(hash, |g| is_key(&self.keys, g))
    }

    pub(super) fn group_index(&mut self, key: Vec<Value>) -> u32 {
        let hash = crate::kernels::key_hash(&key, self.mem.hash_seed());
        let found = self.find_group(hash, |keys, g| {
            keys.iter()
                .zip(&key)
                .all(|(col, v)| crate::kernels::slot_is(col, g, v))
        });
        match found {
            Some(g) => g,
            None => {
                for (col, v) in self.keys.iter_mut().zip(&key) {
                    col.push(v);
                }
                self.new_group(hash)
            }
        }
    }

    /// The group of row `r` of the key `columns`, found by the row's stored values: no key
    /// of values is built.
    pub(super) fn group_index_at(&mut self, columns: &[&Column], r: usize) -> u32 {
        let hash = crate::kernels::slots_hash(columns, r, self.mem.hash_seed());
        let found = self.find_group(hash, |keys, g| {
            keys.iter()
                .zip(columns)
                .all(|(key, col)| crate::kernels::slots_same(col, r, key, g))
        });
        match found {
            Some(g) => g,
            None => {
                for (key, col) in self.keys.iter_mut().zip(columns) {
                    key.push_from(col, r);
                }
                self.new_group(hash)
            }
        }
    }

    /// The group of each of `rows` by one lookup a row, the rows' hashes computed a column
    /// at a time: for batches whose rows are mostly groups of their own.
    pub(super) fn groups_by_hash(&mut self, columns: &[&Column], rows: &[usize]) -> Vec<u32> {
        let seed = self.mem.hash_seed();
        // Per key column of dictionary codes without strings outside the dictionary: each
        // code's hash and one string, filled for the codes of this batch's rows.
        for (k, col) in columns.iter().enumerate() {
            let ColumnVec::Dict(d) = col.data() else {
                self.set_code_texts(k, None);
                continue;
            };
            let kept = d.extra().is_empty()
                && self.code_texts[k]
                    .as_ref()
                    .is_some_and(|t| std::sync::Arc::ptr_eq(&t.dict, &d.dict));
            if !kept {
                // A dictionary far larger than the batch is not worth its table.
                let fits = d.extra().is_empty() && d.dict.len() <= 16 * rows.len() + 64;
                let next = fits.then(|| CodeTexts {
                    dict: d.dict.clone(),
                    hashes: vec![0; d.dict.len()],
                    strings: vec![None; d.dict.len()],
                });
                self.set_code_texts(k, next);
            }
            let Some(texts) = &mut self.code_texts[k] else {
                continue;
            };
            let valid = col.validity();
            for &r in rows {
                let code = d.codes[r] as usize;
                if valid[r] && texts.strings[code].is_none() {
                    let s = &d.dict[code];
                    let one = match self.strings.get(&**s) {
                        Some(one) => one.clone(),
                        None => {
                            self.mem.charge(s.len().saturating_add(48));
                            self.strings.insert(s.clone());
                            s.clone()
                        }
                    };
                    texts.hashes[code] = crate::kernels::text_hash(&one, seed);
                    texts.strings[code] = Some(one);
                }
            }
        }
        let texts = std::mem::take(&mut self.code_texts);
        let of_code: Vec<Option<&[u64]>> = texts
            .iter()
            .map(|t| t.as_ref().map(|t| &t.hashes[..]))
            .collect();
        let hashes = crate::kernels::rows_hash(columns, rows, &of_code, seed);
        // The row's text of a column of codes (`None`: NULL, or another column).
        let text_at = |k: usize, r: usize| -> Option<&std::sync::Arc<str>> {
            let t = texts[k].as_ref()?;
            let ColumnVec::Dict(d) = columns[k].data() else {
                return None;
            };
            t.strings[d.codes[r] as usize]
                .as_ref()
                .filter(|_| columns[k].validity()[r])
        };
        let mut group_of = Vec::with_capacity(rows.len());
        for (rows, hashes) in rows.chunks(64).zip(hashes.chunks(64)) {
            self.table.touch(hashes);
            for (&r, &hash) in rows.iter().zip(hashes) {
                let found = self.find_group(hash, |keys, g| {
                    keys.iter().zip(columns).enumerate().all(|(k, (key, col))| {
                        match (text_at(k, r), key.data()) {
                            (Some(s), ColumnVec::Text(v)) if key.validity()[g] => {
                                std::sync::Arc::ptr_eq(s, &v[g]) || **s == *v[g]
                            }
                            _ => crate::kernels::slots_same(col, r, key, g),
                        }
                    })
                });
                group_of.push(match found {
                    Some(g) => g,
                    None => {
                        for (k, (key, col)) in self.keys.iter_mut().zip(columns).enumerate() {
                            match text_at(k, r) {
                                Some(s) => key.push(&Value::Text(s.clone())),
                                None => key.push_from(col, r),
                            }
                        }
                        self.new_group(hash)
                    }
                });
            }
        }
        self.code_texts = texts;
        group_of
    }

    /// The group whose key the caller has just pushed onto the key columns.
    pub(super) fn new_group(&mut self, hash: u64) -> u32 {
        let existing = self.counts.len();
        if self.mem.is_refused() && existing > 0 {
            for col in &mut self.keys {
                col.truncate(existing);
            }
            return 0;
        }
        let g = u32::try_from(existing).expect("groups fit in u32");
        let gi = g as usize;
        let mut key_bytes = 0usize;
        for col in &self.keys {
            if col.validity()[gi] {
                match col.data() {
                    ColumnVec::Text(v) => key_bytes = key_bytes.saturating_add(v[gi].len()),
                    ColumnVec::Json(v) => {
                        key_bytes = key_bytes.saturating_add(v[gi].as_str().len());
                    }
                    ColumnVec::Bytes(v) => key_bytes = key_bytes.saturating_add(v[gi].len()),
                    ColumnVec::Array(v) => key_bytes = key_bytes.saturating_add(v[gi].byte_len()),
                    _ => {}
                }
            }
        }
        crate::kernels::count_group_keys(1);
        // `GroupTable`'s `slots` and `hashes` are metered directly by `TrackedVec<u64>`, so
        // `Meter` charges the remaining per-group state beyond the hash table spine.
        self.mem.charge(
            crate::meter::GROUP_BYTES
                .saturating_sub(32)
                .saturating_add(key_bytes),
        );
        if self.mem.is_refused() {
            if existing > 0 {
                for col in &mut self.keys {
                    col.truncate(existing);
                }
                return 0;
            }
        } else {
            match self.table.try_insert(hash) {
                Ok(made) => debug_assert_eq!(made, g),
                Err(err) => {
                    self.mem.record_refusal(err);
                    if existing > 0 {
                        for col in &mut self.keys {
                            col.truncate(existing);
                        }
                        return 0;
                    }
                }
            }
        }
        self.counts.push(0);
        // A slot only where the aggregate reads one: sums of a column, extremes of MIN/MAX.
        for ((s, e), agg) in self
            .sums
            .iter_mut()
            .zip(&mut self.extremes)
            .zip(&self.q.aggs)
        {
            if agg.column.is_some() {
                s.push(Sums::default());
            }
            if matches!(agg.func, AggFunc::Min | AggFunc::Max) {
                e.push_group();
            }
        }
        g
    }

    /// Folds the selected `rows` of `batch`: by the typed kernel when every row is selected
    /// and the key and aggregated columns hold no NULL (spec "Executor": one NULL rule),
    /// otherwise by today's per-row fold ([`Aggregator::fold_rows`]).
    pub fn fold(&mut self, layout: &Layout<'_>, batch: &Batch, rows: &[usize]) {
        if rows.len() == batch.len() {
            self.fold_all(layout, batch);
        } else {
            self.fold_rows(layout, batch, rows);
        }
    }

    /// Folds every row of `batch` (no residual filter): the kernel, then today's fold for the
    /// rows it left (a NULL, another type, a key beyond the typed array's span).
    pub fn fold_all(&mut self, layout: &Layout<'_>, batch: &Batch) {
        let n = batch.len();
        let mut flushed: Vec<Vec<SlotTotals>> = Vec::new();
        let mut done = 0;
        if let Some(kernel) = &mut self.kernel
            && n > 0
        {
            let q = self.q;
            let no_nulls = |c| crate::kernels::all_valid(layout.column(batch, c).validity());
            let key = q.group_by.first().copied();
            // Each aggregated column once (`COUNT(v)` and `SUM(v)` read one column).
            let counted_ok = self.counted_columns.iter().copied().all(no_nulls);
            if counted_ok && key.is_none_or(no_nulls) {
                let keys = key.map(|c| {
                    borrow_or_widen_int(layout.column(batch, c), &mut self.key_i64_buf[0])
                });
                let inputs: Option<Vec<&[i64]>> = self
                    .summed_columns
                    .iter()
                    .zip(&mut self.sum_i64_bufs)
                    .map(|(c, buf)| borrow_or_widen_int(layout.column(batch, *c), buf))
                    .collect();
                match (keys, inputs) {
                    (Some(None), _) | (_, None) => {}
                    (keys, Some(inputs)) => {
                        let keys = keys.flatten();
                        let mut from = 0;
                        done = loop {
                            match kernel.fold(self.mem, keys, &inputs, n, from) {
                                Step::Done => break n,
                                Step::Rest { from } => break from,
                                Step::Rebase { from: at, lo, hi } => {
                                    // The window's integer totals go to the groups (as at
                                    // `finish`), and new slots cover the rest of the batch.
                                    let totals = kernel.take_totals();
                                    flushed.push(totals);
                                    if !kernel.rebase(self.mem, lo, hi) {
                                        break at;
                                    }
                                    from = at;
                                }
                            }
                        };
                        crate::kernels::count_kernel_rows(done);
                        if self.mem.is_refused() {
                            return;
                        }
                        // Fold the rows beyond the kernel's span, still typed.
                        if let Some(keys) = keys
                            && done < n
                        {
                            self.sparse.fold(self.mem, keys, &inputs, done);
                            done = n;
                        }
                    }
                }
            }
        }
        if self.mem.is_refused() {
            return;
        }
        for totals in flushed {
            self.merge_totals(totals);
        }
        if self.mem.is_refused() {
            return;
        }
        if done < n {
            if done == 0 && self.q.group_by.is_empty() {
                self.fold_whole_ungrouped(layout, batch);
            } else if done == 0 {
                self.fold_whole_grouped(layout, batch);
            } else {
                let rest: Vec<usize> = (done..n).collect();
                self.fold_rows(layout, batch, &rest);
            }
        }
    }

    /// Whole-batch ungrouped fold (`0..batch.len()`, group `0`), avoiding `(0..n)` and `group_of`
    /// allocations on every batch.
    pub(super) fn fold_whole_ungrouped(&mut self, layout: &Layout<'_>, batch: &Batch) {
        let q = self.q;
        let n = batch.len();
        self.counts[0] += n;
        for (a, agg) in q.aggs.iter().enumerate() {
            let Some(c) = agg.column else {
                continue;
            };
            let src = layout.column(batch, c);
            match agg.func {
                AggFunc::Min | AggFunc::Max => {
                    let is_min = agg.func == AggFunc::Min;
                    if !self.extremes[a].accumulate_all(src, is_min) {
                        let zeros = vec![0; n];
                        self.extremes[a].accumulate_whole(src, &zeros, is_min, self.mem);
                    }
                }
                AggFunc::Count | AggFunc::Sum | AggFunc::Avg => {
                    crate::kernels::accumulate_all(src, &mut self.sums[a][0]);
                }
                AggFunc::CountDistinct | AggFunc::SumDistinct | AggFunc::AvgDistinct => {
                    let (rows, group_of) = self.distinct[a].first_rows_whole(src, self.mem);
                    accumulate(src, &rows, &group_of, &mut self.sums[a]);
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

    /// Whole-batch grouped fold (`0..batch.len()`), avoiding `(0..n)` and per-batch `group_of`
    /// allocations whenever a dense key lookup applies, and using whole-batch typed loops for
    /// `Extremes` and `Sums`.
    pub(super) fn fold_whole_grouped(&mut self, layout: &Layout<'_>, batch: &Batch) {
        let q = self.q;
        let n = batch.len();
        let columns: Vec<&Column> = q
            .group_by
            .iter()
            .map(|c| layout.column(batch, *c))
            .collect();
        let mut group_of = std::mem::take(&mut self.group_buf);
        let dense = self.dense_group_of_whole(&columns, &mut group_of);
        if !dense {
            self.group_buf = group_of;
            let rest: Vec<usize> = (0..n).collect();
            self.fold_rows(layout, batch, &rest);
            return;
        }
        debug_assert_eq!(group_of.len(), n);
        for &g in &group_of {
            self.counts[g as usize] += 1;
        }
        let mut rows_scratch: Option<Vec<usize>> = None;
        for (a, agg) in q.aggs.iter().enumerate() {
            let Some(c) = agg.column else {
                continue;
            };
            let src = layout.column(batch, c);
            match agg.func {
                AggFunc::Min | AggFunc::Max => {
                    let is_min = agg.func == AggFunc::Min;
                    self.extremes[a].accumulate_whole(src, &group_of, is_min, self.mem);
                }
                AggFunc::Count | AggFunc::Sum | AggFunc::Avg => {
                    crate::kernels::accumulate_whole(src, &group_of, &mut self.sums[a]);
                }
                AggFunc::CountDistinct | AggFunc::SumDistinct | AggFunc::AvgDistinct => {
                    let rows = rows_scratch.get_or_insert_with(|| (0..n).collect());
                    let (r, g) = self.distinct[a].first_rows(src, rows, &group_of, self.mem);
                    accumulate(src, &r, &g, &mut self.sums[a]);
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
        self.group_buf = group_of;
    }

    /// Computes `(lo, span)` of `xs` when `hi - lo + 1 <= max_span`, stopping early otherwise.
    pub(super) fn int_span_within(xs: &[i64], max_span: usize) -> Option<(i64, usize)> {
        if xs.is_empty() || max_span == 0 {
            return None;
        }
        let mut lo = i64::MAX;
        let mut hi = i64::MIN;
        for &x in xs {
            lo = lo.min(x);
            hi = hi.max(x);
            if i128::from(hi) - i128::from(lo) >= max_span as i128 {
                return None;
            }
        }
        let span = usize::try_from(i128::from(hi) - i128::from(lo) + 1).ok()?;
        Some((lo, span))
    }

    /// Resolves every row `0..batch.len()` of `columns` into `out` via a direct-indexed cache
    /// (1-key `Dict`, narrow 1-key `I64`, 2-key `(I64, Dict)`/`(Dict, I64)`, or 2-key `(I64, I64)`)
    /// or a whole-batch typed hash lookup (1-key `Text`, wide-span/nullable 1-key `I64`).
    /// Returns `false` if the keys do not qualify (unsupported type, dict extras, >2 keys).
    pub(super) fn dense_group_of_whole(&mut self, columns: &[&Column], out: &mut Vec<u32>) -> bool {
        match columns {
            [col] => match col.data() {
                ColumnVec::Dict(_) => self.dict_group_of_whole(col, out),
                ColumnVec::Int64(xs) => {
                    self.int_group_of_whole(col, xs, out)
                        || self.int_hash_group_of_whole(col, xs, out)
                }
                ColumnVec::Int16(_) | ColumnVec::Int32(_) => {
                    let mut buf = std::mem::take(&mut self.key_i64_buf[0]);
                    let ok = if let Some(xs) = borrow_or_widen_int(col, &mut buf) {
                        self.int_group_of_whole(col, xs, out)
                            || self.int_hash_group_of_whole(col, xs, out)
                    } else {
                        false
                    };
                    self.key_i64_buf[0] = buf;
                    ok
                }
                ColumnVec::Text(xs) => self.text_group_of_whole(col, xs, out),
                _ => false,
            },
            [c0, c1] => match (c0.data(), c1.data()) {
                (ColumnVec::Int64(xs), ColumnVec::Dict(d)) => {
                    self.int_dict_pair_group_of_whole(c0, xs, c1, d, false, out)
                        || self.int_dict_hash_pair_group_of_whole(c0, xs, c1, d, false, out)
                }
                (ColumnVec::Int16(_) | ColumnVec::Int32(_), ColumnVec::Dict(d)) => {
                    let mut buf = std::mem::take(&mut self.key_i64_buf[0]);
                    let ok = if let Some(xs) = borrow_or_widen_int(c0, &mut buf) {
                        self.int_dict_pair_group_of_whole(c0, xs, c1, d, false, out)
                            || self.int_dict_hash_pair_group_of_whole(c0, xs, c1, d, false, out)
                    } else {
                        false
                    };
                    self.key_i64_buf[0] = buf;
                    ok
                }
                (ColumnVec::Dict(d), ColumnVec::Int64(xs)) => {
                    self.int_dict_pair_group_of_whole(c1, xs, c0, d, true, out)
                        || self.int_dict_hash_pair_group_of_whole(c1, xs, c0, d, true, out)
                }
                (ColumnVec::Dict(d), ColumnVec::Int16(_) | ColumnVec::Int32(_)) => {
                    let mut buf = std::mem::take(&mut self.key_i64_buf[0]);
                    let ok = if let Some(xs) = borrow_or_widen_int(c1, &mut buf) {
                        self.int_dict_pair_group_of_whole(c1, xs, c0, d, true, out)
                            || self.int_dict_hash_pair_group_of_whole(c1, xs, c0, d, true, out)
                    } else {
                        false
                    };
                    self.key_i64_buf[0] = buf;
                    ok
                }
                (ColumnVec::Int64(x0), ColumnVec::Int64(x1)) => {
                    self.int_int_pair_group_of_whole(c0, x0, c1, x1, out)
                }
                (
                    ColumnVec::Int16(_) | ColumnVec::Int32(_) | ColumnVec::Int64(_),
                    ColumnVec::Int16(_) | ColumnVec::Int32(_) | ColumnVec::Int64(_),
                ) => {
                    let mut b0 = std::mem::take(&mut self.key_i64_buf[0]);
                    let mut b1 = std::mem::take(&mut self.key_i64_buf[1]);
                    let ok = if let (Some(x0), Some(x1)) = (
                        borrow_or_widen_int(c0, &mut b0),
                        borrow_or_widen_int(c1, &mut b1),
                    ) {
                        self.int_int_pair_group_of_whole(c0, x0, c1, x1, out)
                    } else {
                        false
                    };
                    self.key_i64_buf[0] = b0;
                    self.key_i64_buf[1] = b1;
                    ok
                }
                _ => false,
            },
            _ => false,
        }
    }

    /// Finds or inserts a single non-NULL `Text` key directly without allocating a `Vec<Value>`.
    #[inline]
    pub(super) fn find_or_insert_text(&mut self, s: &std::sync::Arc<str>, hash: u64) -> u32 {
        let found = self.table.find(hash, |g| {
            self.keys[0].validity()[g]
                && matches!(
                    self.keys[0].data(),
                    ColumnVec::Text(v) if std::sync::Arc::ptr_eq(s, &v[g]) || **s == *v[g]
                )
        });
        match found {
            Some(g) => g,
            None => {
                self.keys[0].push_arc_str(std::sync::Arc::clone(s));
                self.new_group(hash)
            }
        }
    }

    /// Finds or inserts a single non-NULL integer key (`Int16`, `Int32`, or `Int64`) directly
    /// without allocating a `Vec<Value>`.
    #[inline]
    pub(super) fn find_or_insert_i64(&mut self, x: i64, hash: u64) -> u32 {
        let found = self.table.find(hash, |g| {
            self.keys[0].validity()[g] && int_slot_eq(&self.keys[0], g, x)
        });
        match found {
            Some(g) => g,
            None => {
                push_int_key(&mut self.keys[0], x);
                self.new_group(hash)
            }
        }
    }

    /// Finds or inserts the single-column `NULL` group without allocating a `Vec<Value>`.
    #[inline]
    pub(super) fn find_or_insert_null(&mut self) -> u32 {
        let hash = crate::kernels::single_null_key_hash(self.mem.hash_seed());
        match self.table.find(hash, |g| !self.keys[0].validity()[g]) {
            Some(g) => g,
            None => {
                self.keys[0].push_null();
                self.new_group(hash)
            }
        }
    }

    /// Whole-batch 1-key `Text` typed hash lookup into `out`: skips repeated adjacent keys in
    /// O(1), batches 64-way `GroupTable::touch` prefetches on the stack, and avoids `Vec<Value>`
    /// and `(0..n)` allocations.
    pub(super) fn text_group_of_whole(
        &mut self,
        col: &Column,
        xs: &[std::sync::Arc<str>],
        out: &mut Vec<u32>,
    ) -> bool {
        if !matches!(self.keys[0].data(), ColumnVec::Text(_)) {
            return false;
        }
        let seed = self.mem.hash_seed();
        out.clear();
        out.reserve(xs.len());
        let valid = col.validity();
        let all_ok = crate::kernels::all_valid(valid);
        let mut null_group: Option<u32> = None;
        let mut last_key: Option<(&std::sync::Arc<str>, u32)> = None;
        let mut hashes = [0u64; 64];
        let mut is_repeat = [false; 64];
        let mut base = 0usize;
        while base < xs.len() {
            let chunk_len = (xs.len() - base).min(64);
            let mut nh = 0usize;
            let mut prev_str: Option<&std::sync::Arc<str>> = last_key.map(|(s, _)| s);
            for (k, rep) in is_repeat.iter_mut().enumerate().take(chunk_len) {
                let r = base + k;
                if !all_ok && !valid[r] {
                    *rep = false;
                    continue;
                }
                let s = &xs[r];
                let same_as_prev =
                    prev_str.is_some_and(|prev| std::sync::Arc::ptr_eq(s, prev) || **s == **prev);
                *rep = same_as_prev;
                if !same_as_prev {
                    hashes[nh] = crate::kernels::single_text_key_hash(s, seed);
                    nh += 1;
                    prev_str = Some(s);
                }
            }
            if nh > 0 {
                self.table.touch(&hashes[..nh]);
            }
            let mut hi = 0usize;
            for (k, &rep) in is_repeat.iter().enumerate().take(chunk_len) {
                let r = base + k;
                let g = if !all_ok && !valid[r] {
                    match null_group {
                        Some(g) => g,
                        None => *null_group.insert(self.find_or_insert_null()),
                    }
                } else if rep {
                    last_key.expect("repeat implies previous valid key").1
                } else {
                    let h = hashes[hi];
                    hi += 1;
                    let s = &xs[r];
                    let g = self.find_or_insert_text(s, h);
                    last_key = Some((s, g));
                    g
                };
                out.push(g);
            }
            base += chunk_len;
        }
        true
    }

    /// Whole-batch 1-key `I64` typed hash lookup into `out` when the span exceeds
    /// `DENSE_GROUP_MAX` or contains NULLs.
    pub(super) fn int_hash_group_of_whole(
        &mut self,
        col: &Column,
        xs: &[i64],
        out: &mut Vec<u32>,
    ) -> bool {
        if !is_int_col(&self.keys[0]) {
            return false;
        }
        let seed = self.mem.hash_seed();
        out.clear();
        out.reserve(xs.len());
        let valid = col.validity();
        let all_ok = crate::kernels::all_valid(valid);
        let mut null_group: Option<u32> = None;
        let mut last_key: Option<(i64, u32)> = None;
        let mut hashes = [0u64; 64];
        let mut is_repeat = [false; 64];
        let mut base = 0usize;
        while base < xs.len() {
            let chunk_len = (xs.len() - base).min(64);
            let mut nh = 0usize;
            let mut prev_x: Option<i64> = last_key.map(|(x, _)| x);
            for (k, rep) in is_repeat.iter_mut().enumerate().take(chunk_len) {
                let r = base + k;
                if !all_ok && !valid[r] {
                    *rep = false;
                    continue;
                }
                let x = xs[r];
                let same_as_prev = prev_x == Some(x);
                *rep = same_as_prev;
                if !same_as_prev {
                    hashes[nh] = crate::kernels::single_i64_key_hash(x, seed);
                    nh += 1;
                    prev_x = Some(x);
                }
            }
            if nh > 0 {
                self.table.touch(&hashes[..nh]);
            }
            let mut hi = 0usize;
            for (k, &rep) in is_repeat.iter().enumerate().take(chunk_len) {
                let r = base + k;
                let g = if !all_ok && !valid[r] {
                    match null_group {
                        Some(g) => g,
                        None => *null_group.insert(self.find_or_insert_null()),
                    }
                } else if rep {
                    last_key.expect("repeat implies previous valid key").1
                } else {
                    let h = hashes[hi];
                    hi += 1;
                    let x = xs[r];
                    let g = self.find_or_insert_i64(x, h);
                    last_key = Some((x, g));
                    g
                };
                out.push(g);
            }
            base += chunk_len;
        }
        true
    }

    /// Takes the cached per-code group vector for `next_dict`, carrying over matching strings
    /// via a linear merge if the dictionary changed between row groups.
    pub(super) fn take_dict_groups(&mut self, next_dict: &DictEntries) -> Vec<u32> {
        match std::mem::take(&mut self.dense) {
            DenseGroups::Dict(dict, groups) if std::sync::Arc::ptr_eq(&dict, next_dict) => groups,
            DenseGroups::Dict(dict, groups) => {
                let mut carried = vec![u32::MAX; next_dict.len()];
                let mut old = 0;
                for (code, s) in next_dict.iter().enumerate() {
                    while old < dict.len() && dict[old].as_ref() < s.as_ref() {
                        old += 1;
                    }
                    if old < dict.len() && dict[old] == *s {
                        carried[code] = groups[old];
                    }
                }
                carried
            }
            _ => vec![u32::MAX; next_dict.len()],
        }
    }

    /// Whole-batch 1-key `Dict` direct group lookup into `out`.
    pub(super) fn dict_group_of_whole(&mut self, col: &Column, out: &mut Vec<u32>) -> bool {
        let ColumnVec::Dict(d) = col.data() else {
            return false;
        };
        if !d.extra().is_empty() || !matches!(self.keys[0].data(), ColumnVec::Text(_)) {
            return false;
        }
        let seed = self.mem.hash_seed();
        let mut groups = self.take_dict_groups(&d.dict);
        out.clear();
        out.reserve(d.codes.len());
        if crate::kernels::all_valid(col.validity()) {
            for &code in &d.codes {
                let code = code as usize;
                if groups[code] == u32::MAX {
                    let s = &d.dict[code];
                    let h = crate::kernels::single_text_key_hash(s, seed);
                    groups[code] = self.find_or_insert_text(s, h);
                }
                out.push(groups[code]);
            }
        } else {
            let mut null = None;
            for (&code, &ok) in d.codes.iter().zip(col.validity()) {
                let g = if ok {
                    let code = code as usize;
                    if groups[code] == u32::MAX {
                        let s = &d.dict[code];
                        let h = crate::kernels::single_text_key_hash(s, seed);
                        groups[code] = self.find_or_insert_text(s, h);
                    }
                    groups[code]
                } else {
                    match null {
                        Some(g) => g,
                        None => *null.insert(self.find_or_insert_null()),
                    }
                };
                out.push(g);
            }
        }
        self.set_dense(DenseGroups::Dict(d.dict.clone(), groups));
        true
    }

    /// Whole-batch 1-key `I64` direct group lookup into `out` (all non-NULL, span <= `DENSE_GROUP_MAX`).
    pub(super) fn int_group_of_whole(
        &mut self,
        col: &Column,
        xs: &[i64],
        out: &mut Vec<u32>,
    ) -> bool {
        if !crate::kernels::all_valid(col.validity()) || !is_int_col(&self.keys[0]) {
            return false;
        }
        let seed = self.mem.hash_seed();
        let mut cache = match std::mem::take(&mut self.dense) {
            DenseGroups::Int(c) => c,
            _ => {
                let Some((lo, span)) = Self::int_span_within(xs, DENSE_GROUP_MAX) else {
                    self.set_dense(DenseGroups::None);
                    return false;
                };
                DenseIntGroups {
                    base: lo,
                    groups: vec![u32::MAX; span.min(DENSE_GROUP_MAX)],
                }
            }
        };
        out.clear();
        out.reserve(xs.len());
        let mut i = 0;
        while i < xs.len() {
            let x = xs[i];
            let off = (x as u64).wrapping_sub(cache.base as u64);
            if off >= cache.groups.len() as u64 {
                let Some((b_lo, b_span)) = Self::int_span_within(&xs[i..], DENSE_GROUP_MAX) else {
                    self.set_dense(DenseGroups::Int(cache));
                    return false;
                };
                let b_hi = i128::from(b_lo) + b_span as i128 - 1;
                let old_lo = i128::from(cache.base);
                let old_hi = old_lo + cache.groups.len() as i128 - 1;
                let new_lo = old_lo.min(i128::from(b_lo));
                let new_hi = old_hi.max(b_hi);
                let new_span = new_hi - new_lo + 1;
                if new_span > DENSE_GROUP_MAX as i128 {
                    self.set_dense(DenseGroups::Int(cache));
                    return false;
                }
                let new_span = usize::try_from(new_span).expect("fits");
                let shift = usize::try_from(old_lo - new_lo).expect("fits");
                let mut grown = vec![u32::MAX; new_span.min(DENSE_GROUP_MAX)];
                grown[shift..shift + cache.groups.len()].copy_from_slice(&cache.groups);
                cache.base = i64::try_from(new_lo).expect("fits");
                cache.groups = grown;
                continue;
            }
            let slot = off as usize;
            let mut g = cache.groups[slot];
            if g == u32::MAX {
                let h = crate::kernels::single_i64_key_hash(x, seed);
                g = self.find_or_insert_i64(x, h);
                cache.groups[slot] = g;
            }
            out.push(g);
            i += 1;
        }
        self.set_dense(DenseGroups::Int(cache));
        true
    }

    /// Whole-batch 2-key `(I64, Dict)` (`dict_first == false`) or `(Dict, I64)` (`dict_first == true`)
    /// direct 2D group lookup into `out` (`int_span * dict.len() <= DENSE_PAIR_MAX`). Larger
    /// products fall through to [`Self::int_dict_hash_pair_group_of_whole`] so multi-group scans
    /// with distinct per-group dictionaries do not repeatedly copy a large sparse 2D table.
    pub(super) fn int_dict_pair_group_of_whole(
        &mut self,
        int_col: &Column,
        xs: &[i64],
        dict_col: &Column,
        d: &rizzdb_core::Dict,
        dict_first: bool,
        out: &mut Vec<u32>,
    ) -> bool {
        const DENSE_PAIR_MAX: usize = 4_096;
        let dict_len = d.dict.len();
        if dict_len == 0
            || !d.extra().is_empty()
            || dict_len > DENSE_PAIR_MAX
            || !crate::kernels::all_valid(int_col.validity())
            || !crate::kernels::all_valid(dict_col.validity())
        {
            return false;
        }
        let max_int_span = DENSE_PAIR_MAX / dict_len;
        let mut cache = match std::mem::take(&mut self.dense) {
            DenseGroups::IntDict(c) if std::sync::Arc::ptr_eq(&c.dict, &d.dict) => c,
            DenseGroups::IntDict(c) => {
                if c.int_span > max_int_span {
                    self.set_dense(DenseGroups::None);
                    return false;
                }
                let mut carried = vec![u32::MAX; (c.int_span * dict_len).min(DENSE_PAIR_MAX)];
                let old_dict_len = c.dict.len();
                let mut old_c = 0;
                for (new_c, s) in d.dict.iter().enumerate() {
                    while old_c < old_dict_len && c.dict[old_c].as_ref() < s.as_ref() {
                        old_c += 1;
                    }
                    if old_c < old_dict_len && c.dict[old_c] == *s {
                        for row in 0..c.int_span {
                            carried[row * dict_len + new_c] = c.groups[row * old_dict_len + old_c];
                        }
                    }
                }
                DensePairGroups {
                    base: c.base,
                    int_span: c.int_span,
                    dict: d.dict.clone(),
                    groups: carried,
                }
            }
            _ => {
                let Some((lo, span)) = Self::int_span_within(xs, max_int_span) else {
                    self.set_dense(DenseGroups::None);
                    return false;
                };
                DensePairGroups {
                    base: lo,
                    int_span: span,
                    dict: d.dict.clone(),
                    groups: vec![u32::MAX; (span * dict_len).min(DENSE_PAIR_MAX)],
                }
            }
        };
        let int_type = self.q.output[usize::from(dict_first)].1;
        out.clear();
        out.reserve(xs.len());
        let mut i = 0;
        while i < xs.len() {
            let x = xs[i];
            let off = (x as u64).wrapping_sub(cache.base as u64);
            if off >= cache.int_span as u64 {
                let Some((b_lo, b_span)) = Self::int_span_within(&xs[i..], max_int_span) else {
                    self.set_dense(DenseGroups::IntDict(cache));
                    return false;
                };
                let b_hi = i128::from(b_lo) + b_span as i128 - 1;
                let old_lo = i128::from(cache.base);
                let old_hi = old_lo + cache.int_span as i128 - 1;
                let new_lo = old_lo.min(i128::from(b_lo));
                let new_hi = old_hi.max(b_hi);
                let new_span = new_hi - new_lo + 1;
                if new_span > max_int_span as i128 {
                    self.set_dense(DenseGroups::IntDict(cache));
                    return false;
                }
                let new_span = usize::try_from(new_span).expect("fits");
                let shift = usize::try_from(old_lo - new_lo).expect("fits");
                let mut grown = vec![u32::MAX; (new_span * dict_len).min(DENSE_PAIR_MAX)];
                grown[shift * dict_len..(shift + cache.int_span) * dict_len]
                    .copy_from_slice(&cache.groups);
                cache.base = i64::try_from(new_lo).expect("fits");
                cache.int_span = new_span;
                cache.groups = grown;
                continue;
            }
            let code = d.codes[i] as usize;
            let slot = off as usize * dict_len + code;
            let mut g = cache.groups[slot];
            if g == u32::MAX {
                let iv = int_key_value(int_type, x);
                let tv = Value::Text(d.dict[code].clone());
                let key = if dict_first {
                    vec![tv, iv]
                } else {
                    vec![iv, tv]
                };
                g = self.group_index(key);
                cache.groups[slot] = g;
            }
            out.push(g);
            i += 1;
        }
        self.set_dense(DenseGroups::IntDict(cache));
        true
    }

    /// Whole-batch 2-key `(I64, Dict)` / `(Dict, I64)` typed hash lookup into `out` when the
    /// 2D dense cache would exceed `DENSE_PAIR_MAX`: pre-hashes each batch dictionary entry once,
    /// batches 64-way `GroupTable::touch` prefetches, and avoids `Vec<Value>` allocations.
    pub(super) fn int_dict_hash_pair_group_of_whole(
        &mut self,
        int_col: &Column,
        xs: &[i64],
        dict_col: &Column,
        d: &rizzdb_core::Dict,
        dict_first: bool,
        out: &mut Vec<u32>,
    ) -> bool {
        let dict_idx = usize::from(!dict_first);
        let int_idx = usize::from(dict_first);
        if d.dict.is_empty()
            || !d.extra().is_empty()
            || !crate::kernels::all_valid(int_col.validity())
            || !crate::kernels::all_valid(dict_col.validity())
            || !matches!(self.keys[dict_idx].data(), ColumnVec::Text(_))
            || !is_int_col(&self.keys[int_idx])
        {
            return false;
        }
        let seed = self.mem.hash_seed();
        let dict_hashes: Vec<u64> = d
            .dict
            .iter()
            .map(|s| crate::kernels::text_hash(s, seed))
            .collect();
        out.clear();
        out.reserve(xs.len());
        let mut last_key: Option<(u32, i64, u32)> = None;
        let mut hashes = [0u64; 64];
        let mut is_repeat = [false; 64];
        let mut base = 0usize;
        while base < xs.len() {
            let chunk_len = (xs.len() - base).min(64);
            let mut nh = 0usize;
            let mut prev = last_key.map(|(c, x, _)| (c, x));
            for (k, rep) in is_repeat.iter_mut().enumerate().take(chunk_len) {
                let r = base + k;
                let code = d.codes[r];
                let x = xs[r];
                let same = prev == Some((code, x));
                *rep = same;
                if !same {
                    hashes[nh] = crate::kernels::pair_text_i64_key_hash(
                        dict_hashes[code as usize],
                        x,
                        dict_first,
                        seed,
                    );
                    nh += 1;
                    prev = Some((code, x));
                }
            }
            if nh > 0 {
                self.table.touch(&hashes[..nh]);
            }
            let mut hi = 0usize;
            for (k, &rep) in is_repeat.iter().enumerate().take(chunk_len) {
                let r = base + k;
                let g = if rep {
                    last_key.expect("repeat implies previous key").2
                } else {
                    let h = hashes[hi];
                    hi += 1;
                    let code = d.codes[r];
                    let x = xs[r];
                    let s = &d.dict[code as usize];
                    let found = self.table.find(h, |g| {
                        self.keys[int_idx].validity()[g]
                            && self.keys[dict_idx].validity()[g]
                            && int_slot_eq(&self.keys[int_idx], g, x)
                            && matches!(
                                self.keys[dict_idx].data(),
                                ColumnVec::Text(v) if std::sync::Arc::ptr_eq(s, &v[g]) || **s == *v[g]
                            )
                    });
                    let g = match found {
                        Some(g) => g,
                        None => {
                            self.keys[dict_idx].push_arc_str(std::sync::Arc::clone(s));
                            push_int_key(&mut self.keys[int_idx], x);
                            self.new_group(h)
                        }
                    };
                    last_key = Some((code, x, g));
                    g
                };
                out.push(g);
            }
            base += chunk_len;
        }
        true
    }

    /// Whole-batch 2-key `(I64, I64)` direct 2D group lookup into `out`
    /// (`span0 * span1 <= DENSE_GROUP_MAX`).
    pub(super) fn int_int_pair_group_of_whole(
        &mut self,
        c0: &Column,
        x0: &[i64],
        c1: &Column,
        x1: &[i64],
        out: &mut Vec<u32>,
    ) -> bool {
        if !crate::kernels::all_valid(c0.validity()) || !crate::kernels::all_valid(c1.validity()) {
            return false;
        }
        let mut cache = match std::mem::take(&mut self.dense) {
            DenseGroups::IntInt(c) => c,
            _ => {
                let Some((lo0, span0)) = Self::int_span_within(x0, DENSE_GROUP_MAX) else {
                    self.set_dense(DenseGroups::None);
                    return false;
                };
                let max1 = DENSE_GROUP_MAX / span0;
                let Some((lo1, span1)) = Self::int_span_within(x1, max1) else {
                    self.set_dense(DenseGroups::None);
                    return false;
                };
                DenseIntPairGroups {
                    base0: lo0,
                    span0,
                    base1: lo1,
                    span1,
                    groups: vec![u32::MAX; (span0 * span1).min(DENSE_GROUP_MAX)],
                }
            }
        };
        let t0 = self.q.output[0].1;
        let t1 = self.q.output[1].1;
        out.clear();
        out.reserve(x0.len());
        let mut i = 0;
        while i < x0.len() {
            let v0 = x0[i];
            let v1 = x1[i];
            let off0 = (v0 as u64).wrapping_sub(cache.base0 as u64);
            let off1 = (v1 as u64).wrapping_sub(cache.base1 as u64);
            if off0 >= cache.span0 as u64 || off1 >= cache.span1 as u64 {
                let Some((b0, s0)) = Self::int_span_within(&x0[i..], DENSE_GROUP_MAX) else {
                    self.set_dense(DenseGroups::IntInt(cache));
                    return false;
                };
                let new_lo0 = i128::from(cache.base0).min(i128::from(b0));
                let new_hi0 = (i128::from(cache.base0) + cache.span0 as i128 - 1)
                    .max(i128::from(b0) + s0 as i128 - 1);
                let new_span0 = new_hi0 - new_lo0 + 1;
                if new_span0 > DENSE_GROUP_MAX as i128 {
                    self.set_dense(DenseGroups::IntInt(cache));
                    return false;
                }
                let new_span0 = usize::try_from(new_span0).expect("fits");
                let max1 = DENSE_GROUP_MAX / new_span0;
                let Some((b1, s1)) = Self::int_span_within(&x1[i..], max1) else {
                    self.set_dense(DenseGroups::IntInt(cache));
                    return false;
                };
                let new_lo1 = i128::from(cache.base1).min(i128::from(b1));
                let new_hi1 = (i128::from(cache.base1) + cache.span1 as i128 - 1)
                    .max(i128::from(b1) + s1 as i128 - 1);
                let new_span1 = new_hi1 - new_lo1 + 1;
                if new_span1 > max1 as i128 {
                    self.set_dense(DenseGroups::IntInt(cache));
                    return false;
                }
                let new_span1 = usize::try_from(new_span1).expect("fits");
                let shift0 = usize::try_from(i128::from(cache.base0) - new_lo0).expect("fits");
                let shift1 = usize::try_from(i128::from(cache.base1) - new_lo1).expect("fits");
                let mut grown = vec![u32::MAX; (new_span0 * new_span1).min(DENSE_GROUP_MAX)];
                for r0 in 0..cache.span0 {
                    let dst = (r0 + shift0) * new_span1 + shift1;
                    let src = r0 * cache.span1;
                    grown[dst..dst + cache.span1]
                        .copy_from_slice(&cache.groups[src..src + cache.span1]);
                }
                cache.base0 = i64::try_from(new_lo0).expect("fits");
                cache.span0 = new_span0;
                cache.base1 = i64::try_from(new_lo1).expect("fits");
                cache.span1 = new_span1;
                cache.groups = grown;
                continue;
            }
            let slot = off0 as usize * cache.span1 + off1 as usize;
            let mut g = cache.groups[slot];
            if g == u32::MAX {
                g = self.group_index(vec![int_key_value(t0, v0), int_key_value(t1, v1)]);
                cache.groups[slot] = g;
            }
            out.push(g);
            i += 1;
        }
        self.set_dense(DenseGroups::IntInt(cache));
        true
    }
}
