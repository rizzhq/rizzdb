//! Wait-free MVCC snapshot evaluation, cross-type coercion, and JSON facet counts.

use super::*;

/// Wait-free immutable snapshot of one segmented JSON path bitmap index (`ADR-0083`).
#[derive(Clone, Debug)]
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub struct JsonBitmapSnapshot {
    /// Index identifier.
    pub index: IndexId,
    /// Owning table identifier.
    pub table: TableId,
    /// Indexed JSON column identifier.
    pub column: ColumnId,
    /// Optional base segment covering `0..=base.max_ts`.
    pub base: Option<Arc<JsonBitmapSegmentReader>>,
    /// Chronologically ordered delta segments (oldest first).
    pub deltas: Vec<Arc<JsonBitmapSegmentReader>>,
    /// Frozen in-memory deltas awaiting flush to `.seg` (oldest first).
    pub frozen: Vec<Arc<JsonBitmapDelta>>,
    /// Active in-memory delta (`PMap`-backed, O(1) cloned at publish).
    pub active: JsonBitmapDelta,
    /// Minimum MVCC snapshot timestamp whose dirty set is complete in this snapshot.
    pub lower: Timestamp,
    /// Exact commit timestamp represented by `base + deltas + frozen + active`.
    pub upper: Timestamp,
}

impl JsonBitmapSnapshot {
    /// Creates an empty snapshot covering `lower..=upper`.
    pub fn empty(
        index: IndexId,
        table: TableId,
        column: ColumnId,
        lower: Timestamp,
        upper: Timestamp,
    ) -> Self {
        Self {
            index,
            table,
            column,
            base: None,
            deltas: Vec::new(),
            frozen: Vec::new(),
            active: JsonBitmapDelta::empty(),
            lower,
            upper,
        }
    }

    /// Whether this snapshot covers `read_ts` (`lower <= read_ts`).
    ///
    /// Commits touching the indexed JSON column apply synchronously inside `CommitSection` before
    /// `visible_ts` advances, so any valid snapshot `read_ts <= visible_ts` with `lower <= read_ts`
    /// is covered even if later commits on other tables or non-JSON columns advanced `visible_ts`
    /// past `self.upper`.
    #[inline]
    pub fn covers(&self, read_ts: Timestamp) -> bool {
        self.lower <= read_ts
    }

    /// Approximate resident memory of the in-memory deltas (active + frozen) in bytes.
    pub fn delta_bytes(&self) -> u64 {
        let frozen_b: u64 = self.frozen.iter().map(|f| f.approx_bytes()).sum();
        self.active.approx_bytes().saturating_add(frozen_b)
    }

    /// Chronological iterator over all in-memory deltas (`frozen`, then `active`).
    pub(super) fn mem_deltas(&self) -> impl Iterator<Item = &JsonBitmapDelta> {
        self.frozen
            .iter()
            .map(Arc::as_ref)
            .chain(std::iter::once(&self.active))
    }

    /// Exact set of rows modified strictly after `read_ts` (`ts > read_ts`).
    /// O(1) empty on the latest snapshot (`read_ts >= self.upper`).
    pub fn dirty_after(&self, read_ts: Timestamp) -> Candidates {
        let mut out = Candidates::new();
        if read_ts >= self.upper {
            return out;
        }
        if let Some(b) = &self.base {
            b.accumulate_dirty_after(read_ts, &mut out);
        }
        for d in &self.deltas {
            d.accumulate_dirty_after(read_ts, &mut out);
        }
        for m in self.mem_deltas() {
            m.accumulate_dirty_after(read_ts, &mut out);
        }
        out
    }

    /// Exact set of live rows of this index as of `self.upper` (O(1) over metadata bitmaps).
    pub fn live_rows_at_upper(&self) -> Candidates {
        let mut live = self
            .base
            .as_ref()
            .map(|b| b.meta().live_ins.clone())
            .unwrap_or_default();
        for d in &self.deltas {
            live.and_not_assign(&d.meta().live_del);
            live.or_assign(&d.meta().live_ins);
        }
        for m in self.mem_deltas() {
            live.and_not_assign_pbitmap(&m.live_del);
            live.or_assign_pbitmap(&m.live_ins);
        }
        live
    }

    /// Exact set of rows with global `overflow_any` as of `self.upper`.
    pub fn overflow_any_at_upper(&self) -> Candidates {
        let mut ov = self
            .base
            .as_ref()
            .filter(|b| !b.meta().overflow_any_add.is_empty())
            .map(|b| b.meta().overflow_any_add.clone())
            .unwrap_or_default();
        for d in &self.deltas {
            if !ov.is_empty() && !d.meta().overflow_any_del.is_empty() {
                ov.and_not_assign(&d.meta().overflow_any_del);
            }
            if !d.meta().overflow_any_add.is_empty() {
                ov.or_assign(&d.meta().overflow_any_add);
            }
            if !ov.is_empty() && !d.meta().live_del.is_empty() {
                ov.and_not_assign(&d.meta().live_del);
            }
        }
        for m in self.mem_deltas() {
            if !ov.is_empty() && !m.overflow_any_del.is_empty() {
                ov.and_not_assign_pbitmap(&m.overflow_any_del);
            }
            if !m.overflow_any_add.is_empty() {
                ov.or_assign_pbitmap(&m.overflow_any_add);
            }
            if !ov.is_empty() && !m.live_del.is_empty() {
                ov.and_not_assign_pbitmap(&m.live_del);
            }
        }
        ov
    }

    /// Exact set of rows matching `key` as of `self.upper`.
    pub fn effective_key_at_upper(&self, key: &JsonKey) -> Result<Candidates> {
        let mut bm = match &self.base {
            Some(b) => b.get_key(Polarity::Add, key)?.unwrap_or_default(),
            None => Candidates::new(),
        };
        for d in &self.deltas {
            if let Some(del) = d.get_key(Polarity::Del, key)? {
                bm.and_not_assign(&del);
            }
            if let Some(add) = d.get_key(Polarity::Add, key)? {
                bm.or_assign(&add);
            }
            if !d.meta().live_del.is_empty() {
                bm.and_not_assign(&d.meta().live_del);
            }
        }
        for m in self.mem_deltas() {
            if let Some(del) = m.del.get(key) {
                bm.and_not_assign_pbitmap(del);
            }
            if let Some(add) = m.add.get(key) {
                bm.or_assign_pbitmap(add);
            }
            if !m.live_del.is_empty() {
                bm.and_not_assign_pbitmap(&m.live_del);
            }
        }
        Ok(bm)
    }

    /// Conservative union of scalar and overflow type bits present across
    /// `base + deltas + frozen + active` for `path` (reads only block directory metadata and
    /// in-memory deltas, zero data blocks).
    pub(super) fn path_type_mask(&self, path: &str) -> u8 {
        let mut mask = 0u8;
        if let Some(b) = &self.base {
            for e in b.blocks_for_path(Polarity::Add, path) {
                mask |= e.type_mask;
            }
        }
        for d in &self.deltas {
            for e in d.blocks_for_path(Polarity::Add, path) {
                mask |= e.type_mask;
            }
        }
        for m in self.mem_deltas() {
            for (k, _) in m.path_add_entries(path) {
                mask |= k.type_bit();
            }
        }
        mask
    }

    /// Whether any segment or in-memory delta has recorded a `Float64` value at `path`.
    pub fn path_has_float(&self, path: &str) -> bool {
        (self.path_type_mask(normalize_json_path(path)) & TYPE_FLOAT64) != 0
    }

    /// Exact set of rows whose `path` overflowed (global `overflow_any` unioned with per-path
    /// `JsonSubKey::Overflow`) as of `self.upper`.
    pub fn path_uncertain_at_upper(&self, path: &str) -> Result<Candidates> {
        let path = normalize_json_path(path);
        let mut unc = self.overflow_any_at_upper();
        let path_ov = self.effective_key_at_upper(&JsonKey::overflow(path))?;
        unc.or_assign(&path_ov);
        Ok(unc)
    }

    /// Exact `(key_hits_at_upper, path_uncertain_at_upper)` for one `(path, scalar)` key, reusing
    /// one `BlockCache` lookup per segment when overflow and scalar share a block.
    pub(super) fn effective_key_and_uncertain(
        &self,
        path: &str,
        key: &JsonKey,
    ) -> Result<(Candidates, Candidates)> {
        let ov_key = JsonKey::overflow(path);
        let mut unc = self.overflow_any_at_upper();
        let (mut path_ov, mut bm) = match &self.base {
            Some(b) => {
                let (ov, val) = b.get_path_overflow_and_key(Polarity::Add, &ov_key, key)?;
                (ov.unwrap_or_default(), val.unwrap_or_default())
            }
            None => (Candidates::new(), Candidates::new()),
        };
        for d in &self.deltas {
            let (ov_del, k_del) = d.get_path_overflow_and_key(Polarity::Del, &ov_key, key)?;
            if let Some(del) = ov_del {
                path_ov.and_not_assign(&del);
            }
            if let Some(del) = k_del {
                bm.and_not_assign(&del);
            }
            let (ov_add, k_add) = d.get_path_overflow_and_key(Polarity::Add, &ov_key, key)?;
            if let Some(add) = ov_add {
                path_ov.or_assign(&add);
            }
            if let Some(add) = k_add {
                bm.or_assign(&add);
            }
            if !d.meta().live_del.is_empty() {
                if !path_ov.is_empty() {
                    path_ov.and_not_assign(&d.meta().live_del);
                }
                if !bm.is_empty() {
                    bm.and_not_assign(&d.meta().live_del);
                }
            }
        }
        for m in self.mem_deltas() {
            if let Some(del) = m.del.get(&ov_key) {
                path_ov.and_not_assign_pbitmap(del);
            }
            if let Some(add) = m.add.get(&ov_key) {
                path_ov.or_assign_pbitmap(add);
            }
            if let Some(del) = m.del.get(key) {
                bm.and_not_assign_pbitmap(del);
            }
            if let Some(add) = m.add.get(key) {
                bm.or_assign_pbitmap(add);
            }
            if !m.live_del.is_empty() {
                if !path_ov.is_empty() {
                    path_ov.and_not_assign_pbitmap(&m.live_del);
                }
                if !bm.is_empty() {
                    bm.and_not_assign_pbitmap(&m.live_del);
                }
            }
        }
        if !path_ov.is_empty() {
            unc.or_assign(&path_ov);
        }
        Ok((bm, unc))
    }

    /// Collects exact effective bitmaps at `self.upper` for every scalar value of `path` matching
    /// `predicate`, applying `base -> deltas -> frozen -> active` chronologically per value so
    /// deletions cancel cleanly. Polls `res.check_cancel()` and charges working-set growth to `res`.
    pub(super) fn collect_matching_path_values(
        &self,
        path: &str,
        res: &dyn Resources,
        predicate: impl Fn(&Value) -> bool,
    ) -> Result<Candidates> {
        res.check_cancel()?;
        let mut mem = Reservation::new(res);
        let has_overlays = !self.deltas.is_empty()
            || !self.frozen.is_empty()
            || !self.active.live_del.is_empty()
            || self.active.path_add_entries(path).next().is_some()
            || self.active.path_del_entries(path).next().is_some();
        if !has_overlays {
            let mut hits = Candidates::new();
            let mut tracked_hits_bytes = 0u64;
            if let Some(b) = &self.base {
                for entry in b.blocks_for_path(Polarity::Add, path) {
                    res.check_cancel()?;
                    let block = b.read_block(entry)?;
                    for (k, bm) in block.entries_for_path(path) {
                        if let JsonSubKey::Scalar(v) = &k.sub
                            && predicate(v)
                        {
                            hits.or_assign(bm);
                            let after = hits.heap_bytes();
                            if after > tracked_hits_bytes {
                                mem.grow(
                                    usize::try_from(after - tracked_hits_bytes)
                                        .unwrap_or(usize::MAX),
                                )?;
                                tracked_hits_bytes = after;
                            }
                        }
                    }
                }
            }
            return Ok(hits);
        }

        let mut by_val: BTreeMap<Value, Candidates> = BTreeMap::new();
        let entry_overhead = |v: &Value| -> usize {
            std::mem::size_of::<(Value, Candidates)>()
                .saturating_add(usize::try_from(value_heap_bytes(v)).unwrap_or(usize::MAX))
                .saturating_add(64)
        };
        let add_candidates = |v: &Value,
                              bm: &Candidates,
                              by_val: &mut BTreeMap<Value, Candidates>,
                              mem: &mut Reservation<'_>|
         -> Result<()> {
            if let Some(dst) = by_val.get_mut(v) {
                let before = dst.heap_bytes();
                dst.or_assign(bm);
                let after = dst.heap_bytes();
                if after > before {
                    mem.grow(usize::try_from(after - before).unwrap_or(usize::MAX))?;
                }
            } else {
                let bm_bytes = usize::try_from(bm.heap_bytes()).unwrap_or(usize::MAX);
                mem.grow(entry_overhead(v).saturating_add(bm_bytes))?;
                by_val.insert(v.clone(), bm.clone());
            }
            Ok(())
        };
        let add_pbitmap = |v: &Value,
                           bm: &PBitmap,
                           by_val: &mut BTreeMap<Value, Candidates>,
                           mem: &mut Reservation<'_>|
         -> Result<()> {
            if let Some(dst) = by_val.get_mut(v) {
                let before = dst.heap_bytes();
                dst.or_assign_pbitmap(bm);
                let after = dst.heap_bytes();
                if after > before {
                    mem.grow(usize::try_from(after - before).unwrap_or(usize::MAX))?;
                }
            } else {
                let mut c = Candidates::new();
                c.or_assign_pbitmap(bm);
                let bm_bytes = usize::try_from(c.heap_bytes()).unwrap_or(usize::MAX);
                mem.grow(entry_overhead(v).saturating_add(bm_bytes))?;
                by_val.insert(v.clone(), c);
            }
            Ok(())
        };

        let apply_seg = |seg: &JsonBitmapSegmentReader,
                         polarity: Polarity,
                         by_val: &mut BTreeMap<Value, Candidates>,
                         mem: &mut Reservation<'_>|
         -> Result<()> {
            for entry in seg.blocks_for_path(polarity, path) {
                res.check_cancel()?;
                let block = seg.read_block(entry)?;
                for (k, bm) in block.entries_for_path(path) {
                    if let JsonSubKey::Scalar(v) = &k.sub
                        && predicate(v)
                    {
                        match polarity {
                            Polarity::Add => add_candidates(v, bm, by_val, mem)?,
                            Polarity::Del => {
                                if let Some(dst) = by_val.get_mut(v) {
                                    dst.and_not_assign(bm);
                                }
                            }
                        }
                    }
                }
            }
            Ok(())
        };

        if let Some(b) = &self.base {
            apply_seg(b, Polarity::Add, &mut by_val, &mut mem)?;
        }
        for d in &self.deltas {
            res.check_cancel()?;
            apply_seg(d, Polarity::Del, &mut by_val, &mut mem)?;
            apply_seg(d, Polarity::Add, &mut by_val, &mut mem)?;
            if !d.meta().live_del.is_empty() {
                for (idx, dst) in by_val.values_mut().enumerate() {
                    if (idx & 0xFF) == 0 {
                        res.check_cancel()?;
                    }
                    dst.and_not_assign(&d.meta().live_del);
                }
            }
        }
        for m in self.mem_deltas() {
            res.check_cancel()?;
            for (idx, (k, bm)) in m.path_del_entries(path).enumerate() {
                if (idx & 0xFF) == 0 {
                    res.check_cancel()?;
                }
                if let JsonSubKey::Scalar(v) = &k.sub
                    && predicate(v)
                    && let Some(dst) = by_val.get_mut(v)
                {
                    dst.and_not_assign_pbitmap(bm);
                }
            }
            for (idx, (k, bm)) in m.path_add_entries(path).enumerate() {
                if (idx & 0xFF) == 0 {
                    res.check_cancel()?;
                }
                if let JsonSubKey::Scalar(v) = &k.sub
                    && predicate(v)
                {
                    add_pbitmap(v, bm, &mut by_val, &mut mem)?;
                }
            }
            if !m.live_del.is_empty() {
                for (idx, dst) in by_val.values_mut().enumerate() {
                    if (idx & 0xFF) == 0 {
                        res.check_cancel()?;
                    }
                    dst.and_not_assign_pbitmap(&m.live_del);
                }
            }
        }

        let mut hits = Candidates::new();
        for (idx, (_, bm)) in by_val.into_iter().enumerate() {
            if (idx & 0xFF) == 0 {
                res.check_cancel()?;
            }
            hits.or_assign(&bm);
        }
        Ok(hits)
    }

    /// Returns `(exact_hits_at_upper, uncertain_overflow_docs_at_upper)` for documents where
    /// `path` equals any value in `values` (matching `JsonBitmapIndex::match_values` coercion
    /// rules exactly).
    pub fn match_values(
        &self,
        path: &str,
        values: &[Value],
        res: &dyn Resources,
    ) -> Result<(Candidates, Candidates)> {
        res.check_cancel()?;
        let path = normalize_json_path(path);
        let mut mem = rizzdb_core::ctx::Reservation::new(res);
        if values.is_empty() {
            let uncertain = self.path_uncertain_at_upper(path)?;
            mem.grow(usize::try_from(uncertain.heap_bytes()).unwrap_or(usize::MAX))?;
            return Ok((Candidates::new(), uncertain));
        }
        let type_mask = self.path_type_mask(path);
        if values.len() == 1 {
            let v = &values[0];
            let no_extra = match v {
                Value::Float64(_) => (type_mask & TYPE_INT64) == 0,
                Value::Text(_) => (type_mask & !TYPE_TEXT) == 0,
                _ => true,
            };
            if no_extra {
                let (hits, uncertain) =
                    self.effective_key_and_uncertain(path, &JsonKey::scalar(path, v.clone()))?;
                let bytes =
                    usize::try_from(hits.heap_bytes().saturating_add(uncertain.heap_bytes()))
                        .unwrap_or(usize::MAX);
                mem.grow(bytes)?;
                return Ok((hits, uncertain));
            }
        }
        let uncertain = self.path_uncertain_at_upper(path)?;
        let unc_bytes = usize::try_from(uncertain.heap_bytes()).unwrap_or(usize::MAX);
        if unc_bytes > 0 {
            mem.grow(unc_bytes)?;
        }
        if type_mask == 0 {
            return Ok((Candidates::new(), uncertain));
        }
        let mut hits: Option<Candidates> = None;
        let mut hits_bytes = 0usize;
        let mut need_text_coercion: Vec<&Value> = Vec::new();
        let mut need_float_i64_ranges: Vec<(i64, i64, rizzdb_core::F64)> = Vec::new();

        for v in values {
            res.check_cancel()?;
            let key = JsonKey::scalar(path, v.clone());
            let bm = self.effective_key_at_upper(&key)?;
            match &mut hits {
                Some(acc) => acc.or_assign(&bm),
                None => hits = Some(bm),
            }
            if let Some(acc) = &hits {
                let new_b = usize::try_from(acc.heap_bytes()).unwrap_or(usize::MAX);
                if new_b > hits_bytes {
                    mem.grow(new_b - hits_bytes)?;
                    hits_bytes = new_b;
                }
            }
            match v {
                Value::Float64(f) if (type_mask & TYPE_INT64) != 0 => {
                    if let Some((lo, hi)) = rizzdb_core::f64_rounding_i64_range(*f) {
                        if lo == hi {
                            if rizzdb_core::i64_rounds_to_f64(lo, *f) {
                                let bm = self.effective_key_at_upper(&JsonKey::scalar(
                                    path,
                                    Value::Int64(lo),
                                ))?;
                                if let Some(acc) = &mut hits {
                                    acc.or_assign(&bm);
                                    let new_b =
                                        usize::try_from(acc.heap_bytes()).unwrap_or(usize::MAX);
                                    if new_b > hits_bytes {
                                        mem.grow(new_b - hits_bytes)?;
                                        hits_bytes = new_b;
                                    }
                                }
                            }
                        } else {
                            need_float_i64_ranges.push((lo, hi, *f));
                        }
                    }
                }
                Value::Text(_) if (type_mask & !TYPE_TEXT) != 0 => {
                    need_text_coercion.push(v);
                }
                _ => {}
            }
        }

        let mut hits = hits.unwrap_or_default();
        if !need_float_i64_ranges.is_empty() || !need_text_coercion.is_empty() {
            let extra = self.collect_matching_path_values(path, res, |k| {
                if let Value::Int64(iv) = k
                    && need_float_i64_ranges.iter().any(|&(lo, hi, f)| {
                        *iv >= lo && *iv <= hi && rizzdb_core::i64_rounds_to_f64(*iv, f)
                    })
                {
                    return true;
                }
                if !need_text_coercion.is_empty() && !matches!(k, Value::Text(_)) {
                    let coerced = coerce_shredded_scalar(k, DataType::Text);
                    if need_text_coercion.iter().any(|target| coerced == **target) {
                        return true;
                    }
                }
                false
            })?;
            hits.or_assign(&extra);
            let new_b = usize::try_from(hits.heap_bytes()).unwrap_or(usize::MAX);
            if new_b > hits_bytes {
                mem.grow(new_b - hits_bytes)?;
            }
        }

        Ok((hits, uncertain))
    }

    /// Returns `(exact_hits_at_upper, uncertain_overflow_docs_at_upper)` for documents where
    /// `path`, interpreted as `target_type`, falls within `range`.
    pub fn match_range(
        &self,
        path: &str,
        target_type: DataType,
        range: &ValueRange,
        res: &dyn Resources,
    ) -> Result<(Candidates, Candidates)> {
        res.check_cancel()?;
        let mut mem = rizzdb_core::ctx::Reservation::new(res);
        let path = normalize_json_path(path);
        let type_mask = self.path_type_mask(path);
        if type_mask == 0 {
            let uncertain = self.path_uncertain_at_upper(path)?;
            mem.grow(usize::try_from(uncertain.heap_bytes()).unwrap_or(usize::MAX))?;
            return Ok((Candidates::new(), uncertain));
        }

        let charge_pair = |mem: &mut rizzdb_core::ctx::Reservation<'_>,
                           hits: &Candidates,
                           uncertain: &Candidates|
         -> Result<()> {
            let bytes = usize::try_from(hits.heap_bytes().saturating_add(uncertain.heap_bytes()))
                .unwrap_or(usize::MAX);
            if bytes > mem.bytes() {
                mem.grow(bytes - mem.bytes())?;
            }
            Ok(())
        };

        match target_type {
            DataType::Int64 => {
                if (type_mask & TYPE_INT64) == 0 {
                    let uncertain = self.path_uncertain_at_upper(path)?;
                    charge_pair(&mut mem, &Candidates::new(), &uncertain)?;
                    return Ok((Candidates::new(), uncertain));
                }
                if let (Bound::Included(lo), Bound::Included(hi)) = (&range.lower, &range.upper)
                    && lo == hi
                    && matches!(lo, Value::Int64(_))
                {
                    let (hits, uncertain) =
                        self.effective_key_and_uncertain(path, &JsonKey::scalar(path, lo.clone()))?;
                    charge_pair(&mut mem, &hits, &uncertain)?;
                    return Ok((hits, uncertain));
                }
                let uncertain = self.path_uncertain_at_upper(path)?;
                mem.grow(usize::try_from(uncertain.heap_bytes()).unwrap_or(usize::MAX))?;
                let lo = match &range.lower {
                    Bound::Unbounded => Bound::Included(Value::Int64(i64::MIN)),
                    Bound::Included(v) => Bound::Included(v.clone()),
                    Bound::Excluded(v) => Bound::Excluded(v.clone()),
                };
                let hi = match &range.upper {
                    Bound::Unbounded => Bound::Included(Value::Int64(i64::MAX)),
                    Bound::Included(v) => Bound::Included(v.clone()),
                    Bound::Excluded(v) => Bound::Excluded(v.clone()),
                };
                if lower_exceeds_upper(&lo, &hi) {
                    return Ok((Candidates::new(), uncertain));
                }
                let hits = self.collect_matching_path_values(path, res, |k| {
                    matches!(k, Value::Int64(_)) && value_in_range(k, &lo, &hi)
                })?;
                charge_pair(&mut mem, &hits, &uncertain)?;
                Ok((hits, uncertain))
            }
            DataType::Bool => {
                let uncertain = self.path_uncertain_at_upper(path)?;
                mem.grow(usize::try_from(uncertain.heap_bytes()).unwrap_or(usize::MAX))?;
                if (type_mask & TYPE_BOOL) == 0 {
                    return Ok((Candidates::new(), uncertain));
                }
                let mut hits = Candidates::new();
                for b in [false, true] {
                    res.check_cancel()?;
                    let v = Value::Bool(b);
                    if value_in_range(&v, &range.lower, &range.upper) {
                        let bm = self.effective_key_at_upper(&JsonKey::scalar(path, v))?;
                        hits.or_assign(&bm);
                        charge_pair(&mut mem, &hits, &uncertain)?;
                    }
                }
                Ok((hits, uncertain))
            }
            DataType::Text => {
                if (type_mask & !TYPE_TEXT) == 0 {
                    if let (Bound::Included(lo), Bound::Included(hi)) = (&range.lower, &range.upper)
                        && lo == hi
                        && matches!(lo, Value::Text(_))
                    {
                        let (hits, uncertain) = self.effective_key_and_uncertain(
                            path,
                            &JsonKey::scalar(path, lo.clone()),
                        )?;
                        charge_pair(&mut mem, &hits, &uncertain)?;
                        return Ok((hits, uncertain));
                    }
                    let uncertain = self.path_uncertain_at_upper(path)?;
                    mem.grow(usize::try_from(uncertain.heap_bytes()).unwrap_or(usize::MAX))?;
                    if lower_exceeds_upper(&range.lower, &range.upper) {
                        return Ok((Candidates::new(), uncertain));
                    }
                    let hits = self.collect_matching_path_values(path, res, |k| {
                        matches!(k, Value::Text(_)) && value_in_range(k, &range.lower, &range.upper)
                    })?;
                    charge_pair(&mut mem, &hits, &uncertain)?;
                    Ok((hits, uncertain))
                } else {
                    let uncertain = self.path_uncertain_at_upper(path)?;
                    mem.grow(usize::try_from(uncertain.heap_bytes()).unwrap_or(usize::MAX))?;
                    let hits = self.collect_matching_path_values(path, res, |k| {
                        let coerced = coerce_shredded_scalar(k, DataType::Text);
                        coerced != Value::Null
                            && value_in_range(&coerced, &range.lower, &range.upper)
                    })?;
                    charge_pair(&mut mem, &hits, &uncertain)?;
                    Ok((hits, uncertain))
                }
            }
            DataType::Float64 => {
                let uncertain = self.path_uncertain_at_upper(path)?;
                mem.grow(usize::try_from(uncertain.heap_bytes()).unwrap_or(usize::MAX))?;
                let hits = self.collect_matching_path_values(path, res, |k| {
                    let coerced = coerce_shredded_scalar(k, DataType::Float64);
                    coerced != Value::Null && value_in_range(&coerced, &range.lower, &range.upper)
                })?;
                charge_pair(&mut mem, &hits, &uncertain)?;
                Ok((hits, uncertain))
            }
            _ => {
                let uncertain = self.path_uncertain_at_upper(path)?;
                charge_pair(&mut mem, &Candidates::new(), &uncertain)?;
                Ok((Candidates::new(), uncertain))
            }
        }
    }

    /// Computes exact clean scalar value counts for `path` within `clean` (which must already
    /// exclude dirty, own-write, and overflow rows), using signed `i64` additive counting across
    /// `base + deltas + frozen + active` with zero bitmap cloning on the hot path (`ADR-0083`).
    pub fn clean_path_counts(
        &self,
        path: &str,
        clean: &DenseCandidates,
        res: &dyn Resources,
    ) -> Result<BTreeMap<Value, usize>> {
        res.check_cancel()?;
        let mut mem = Reservation::new(res);
        let path = normalize_json_path(path);
        let has_overlays = !self.deltas.is_empty()
            || !self.frozen.is_empty()
            || self.active.path_add_entries(path).next().is_some()
            || self.active.path_del_entries(path).next().is_some();

        let entry_bytes = |v: &Value| -> usize {
            std::mem::size_of::<(Value, i64)>()
                .saturating_add(usize::try_from(value_heap_bytes(v)).unwrap_or(usize::MAX))
                .saturating_add(64)
        };

        if !has_overlays {
            let mut out = BTreeMap::new();
            if let Some(b) = &self.base {
                for entry in b.blocks_for_path(Polarity::Add, path) {
                    res.check_cancel()?;
                    let block = b.read_block(entry)?;
                    for (k, bm) in block.entries_for_path(path) {
                        if let JsonSubKey::Scalar(v) = &k.sub {
                            let n = clean.and_len_candidates(bm);
                            if n > 0 {
                                if !out.contains_key(v) {
                                    mem.grow(entry_bytes(v))?;
                                }
                                out.insert(v.clone(), usize::try_from(n).expect("fits usize"));
                            }
                        }
                    }
                }
            }
            return Ok(out);
        }

        let mut acc: BTreeMap<Value, i64> = BTreeMap::new();
        let bump_count = |v: &Value,
                          delta: i64,
                          acc: &mut BTreeMap<Value, i64>,
                          mem: &mut Reservation<'_>|
         -> Result<()> {
            if let Some(slot) = acc.get_mut(v) {
                *slot += delta;
            } else {
                mem.grow(entry_bytes(v))?;
                acc.insert(v.clone(), delta);
            }
            Ok(())
        };

        let apply_seg_counts = |seg: &JsonBitmapSegmentReader,
                                polarity: Polarity,
                                sign: i64,
                                acc: &mut BTreeMap<Value, i64>,
                                mem: &mut Reservation<'_>|
         -> Result<()> {
            for entry in seg.blocks_for_path(polarity, path) {
                res.check_cancel()?;
                let block = seg.read_block(entry)?;
                for (k, bm) in block.entries_for_path(path) {
                    if let JsonSubKey::Scalar(v) = &k.sub {
                        let n = clean.and_len_candidates(bm);
                        if n > 0 {
                            let delta = sign * i64::try_from(n).expect("fits i64");
                            bump_count(v, delta, acc, mem)?;
                        }
                    }
                }
            }
            Ok(())
        };

        if let Some(b) = &self.base {
            apply_seg_counts(b, Polarity::Add, 1, &mut acc, &mut mem)?;
        }
        for d in &self.deltas {
            res.check_cancel()?;
            apply_seg_counts(d, Polarity::Add, 1, &mut acc, &mut mem)?;
            apply_seg_counts(d, Polarity::Del, -1, &mut acc, &mut mem)?;
        }
        fn apply_mem_counts<'a>(
            entries: impl Iterator<Item = (&'a JsonKey, &'a PBitmap)>,
            sign: i64,
            clean: &DenseCandidates,
            res: &dyn Resources,
            acc: &mut BTreeMap<Value, i64>,
            mem: &mut Reservation<'_>,
            bump: &impl Fn(&Value, i64, &mut BTreeMap<Value, i64>, &mut Reservation<'_>) -> Result<()>,
        ) -> Result<()> {
            for (idx, (k, bm)) in entries.enumerate() {
                if (idx & 0xFF) == 0 {
                    res.check_cancel()?;
                }
                if let JsonSubKey::Scalar(v) = &k.sub {
                    let n = clean.and_len(bm);
                    if n > 0 {
                        let delta = sign * i64::try_from(n).expect("fits i64");
                        bump(v, delta, acc, mem)?;
                    }
                }
            }
            Ok(())
        }
        for m in self.mem_deltas() {
            res.check_cancel()?;
            apply_mem_counts(
                m.path_add_entries(path),
                1,
                clean,
                res,
                &mut acc,
                &mut mem,
                &bump_count,
            )?;
            apply_mem_counts(
                m.path_del_entries(path),
                -1,
                clean,
                res,
                &mut acc,
                &mut mem,
                &bump_count,
            )?;
        }

        let mut out = BTreeMap::new();
        for (idx, (v, cnt)) in acc.into_iter().enumerate() {
            if (idx & 0xFF) == 0 {
                res.check_cancel()?;
            }
            debug_assert!(cnt >= 0, "negative signed json facet count {cnt} for {v:?}");
            if cnt > 0 {
                out.insert(v, usize::try_from(cnt).expect("fits usize"));
            }
        }
        Ok(out)
    }

    /// Summary statistics (`doc_count`, `path_count`, `value_count`, `memory_bytes` of resident
    /// deltas) for diagnostics and `Engine::json_bitmap_stats`.
    pub fn stats(&self) -> JsonBitmapStats {
        let doc_count = self.live_rows_at_upper().len();
        let memory_bytes = usize::try_from(self.delta_bytes()).unwrap_or(usize::MAX);
        // Estimate distinct paths & scalar values without reading data blocks when base-only,
        // or folding distinct path names from active/frozen deltas when overlays exist.
        let mut path_count = self.base.as_ref().map_or(0usize, |b| {
            usize::try_from(b.meta().path_count).unwrap_or(usize::MAX)
        });
        let mut value_count = self.base.as_ref().map_or(0usize, |b| {
            usize::try_from(b.meta().value_count).unwrap_or(usize::MAX)
        });
        if self.base.is_none() {
            let mut paths = BTreeSet::new();
            let mut values = BTreeSet::new();
            for d in &self.deltas {
                for b in &d.meta().add_blocks {
                    paths.insert(b.first_key.path.clone());
                    paths.insert(b.last_key.path.clone());
                }
                value_count = value_count
                    .saturating_add(usize::try_from(d.meta().value_count).unwrap_or(usize::MAX));
            }
            for f in &self.frozen {
                for (k, _) in f.add.iter() {
                    paths.insert(k.path.clone());
                    if matches!(k.sub, JsonSubKey::Scalar(_)) {
                        values.insert(k.clone());
                    }
                }
            }
            for (k, _) in self.active.add.iter() {
                paths.insert(k.path.clone());
                if matches!(k.sub, JsonSubKey::Scalar(_)) {
                    values.insert(k.clone());
                }
            }
            path_count = paths.len();
            value_count = value_count.max(values.len());
        } else {
            // Include any new paths in overlays beyond base.
            let mut overlay_paths = BTreeSet::new();
            let mut overlay_values = 0usize;
            for d in &self.deltas {
                overlay_values = overlay_values
                    .saturating_add(usize::try_from(d.meta().value_count).unwrap_or(usize::MAX));
            }
            for f in &self.frozen {
                for (k, _) in f.add.iter() {
                    overlay_paths.insert(k.path.as_str());
                    if matches!(k.sub, JsonSubKey::Scalar(_)) {
                        overlay_values += 1;
                    }
                }
            }
            for (k, _) in self.active.add.iter() {
                overlay_paths.insert(k.path.as_str());
                if matches!(k.sub, JsonSubKey::Scalar(_)) {
                    overlay_values += 1;
                }
            }
            path_count = path_count.max(overlay_paths.len());
            value_count = value_count.max(overlay_values);
        }
        JsonBitmapStats {
            doc_count,
            path_count,
            value_count,
            memory_bytes,
        }
    }
}

pub(super) fn estimate_entry_bytes(key: &JsonKey, bm: &Candidates) -> usize {
    let val_bytes = match &key.sub {
        JsonSubKey::Overflow => 1,
        JsonSubKey::Scalar(Value::Text(s)) => 5 + s.len(),
        JsonSubKey::Scalar(Value::Bytes(b)) => 5 + b.len(),
        JsonSubKey::Scalar(_) => 10,
    };
    let bm_bytes: usize = bm.chunks().map(|(_, c)| 12 + c.serialized_size()).sum();
    4 + key.path.len() + val_bytes + 4 + bm_bytes
}

pub(super) fn put_json_key(w: &mut Writer, key: &JsonKey) {
    w.len(key.path.len());
    w.raw(key.path.as_bytes());
    match &key.sub {
        JsonSubKey::Overflow => w.u8(0),
        JsonSubKey::Scalar(v) => {
            w.u8(1);
            put_value(w, v);
        }
    }
}

pub(super) fn get_json_key(file: &str, r: &mut Reader<'_>) -> Result<JsonKey> {
    let plen = r.u32().map_err(|e| seg_decode_err(file, e))? as usize;
    if plen == 0 || plen > MAX_JSON_BITMAP_PATH_LEN {
        return Err(corrupted(
            file,
            format!("invalid json key path length {plen}"),
        ));
    }
    let pbytes = r.bytes(plen).map_err(|e| seg_decode_err(file, e))?;
    let path = std::str::from_utf8(pbytes)
        .map_err(|_| corrupted(file, "invalid utf-8 json key path"))?
        .to_owned();
    let tag = r.u8().map_err(|e| seg_decode_err(file, e))?;
    let sub = match tag {
        0 => JsonSubKey::Overflow,
        1 => JsonSubKey::Scalar(get_value(r).map_err(|e| seg_decode_err(file, e))?),
        other => return Err(corrupted(file, format!("invalid json sub-key tag {other}"))),
    };
    Ok(JsonKey { path, sub })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn encode_json_meta(
    file: &str,
    index: IndexId,
    table: TableId,
    column: ColumnId,
    is_base: bool,
    min_ts: Timestamp,
    max_ts: Timestamp,
    lower_ts: Timestamp,
    row_count: u64,
    path_count: u64,
    value_count: u64,
    live_ins: &Candidates,
    live_del: &Candidates,
    overflow_any_add: &Candidates,
    overflow_any_del: &Candidates,
    dirty_by_ts: &BTreeMap<Timestamp, Candidates>,
    add_blocks: &[JsonBlockDirEntry],
    del_blocks: &[JsonBlockDirEntry],
) -> Result<Vec<u8>> {
    let mut w = Writer::new();
    w.u8(FORMAT_VERSION);
    w.u8(IndexSegmentFamily::JsonBitmap.tag());
    w.u8(u8::from(is_base));
    w.u8(0); // flags
    w.u32(index.get());
    w.u32(table.get());
    w.u16(column.get());
    w.u64(min_ts.get());
    w.u64(max_ts.get());
    w.u64(lower_ts.get());
    w.u64(row_count);
    w.u64(path_count);
    w.u64(value_count);
    put_candidates(&mut w, live_ins);
    put_candidates(&mut w, live_del);
    put_candidates(&mut w, overflow_any_add);
    put_candidates(&mut w, overflow_any_del);
    put_dirty_by_ts(file, &mut w, dirty_by_ts)?;
    put_json_block_dir(file, &mut w, add_blocks)?;
    put_json_block_dir(file, &mut w, del_blocks)?;
    Ok(w.into_bytes())
}

pub(super) fn put_json_block_dir(
    file: &str,
    w: &mut Writer,
    dir: &[JsonBlockDirEntry],
) -> Result<()> {
    let n = u32::try_from(dir.len())
        .map_err(|_| io_err(file, "json block directory length exceeds u32"))?;
    w.u32(n);
    for b in dir {
        w.u64(b.offset);
        w.u32(b.len);
        put_json_key(w, &b.first_key);
        put_json_key(w, &b.last_key);
        w.u8(b.type_mask);
        w.u32(b.entry_count);
        w.u64(b.row_sum);
    }
    Ok(())
}

pub(super) fn decode_json_meta(
    file: &str,
    bytes: &[u8],
    data_start: u64,
    data_end: u64,
    memory: &Arc<MemoryManager>,
) -> Result<JsonSegmentMeta> {
    let mut r = Reader::new(bytes);
    let version = r.u8().map_err(|e| seg_decode_err(file, e))?;
    if version != FORMAT_VERSION {
        return Err(corrupted(
            file,
            format!("unsupported json bitmap segment format version {version}"),
        ));
    }
    let family = r.u8().map_err(|e| seg_decode_err(file, e))?;
    if family != IndexSegmentFamily::JsonBitmap.tag() {
        return Err(corrupted(
            file,
            format!("unexpected segment family tag {family}"),
        ));
    }
    let is_base = match r.u8().map_err(|e| seg_decode_err(file, e))? {
        0 => false,
        1 => true,
        other => return Err(corrupted(file, format!("invalid is_base byte {other}"))),
    };
    let flags = r.u8().map_err(|e| seg_decode_err(file, e))?;
    if flags != 0 {
        return Err(corrupted(
            file,
            format!("unknown json bitmap segment flags {flags}"),
        ));
    }
    let index = IndexId::new(r.u32().map_err(|e| seg_decode_err(file, e))?);
    let table = TableId::new(r.u32().map_err(|e| seg_decode_err(file, e))?);
    let column = ColumnId::new(r.u16().map_err(|e| seg_decode_err(file, e))?);
    let min_ts = Timestamp::new(r.u64().map_err(|e| seg_decode_err(file, e))?);
    let max_ts = Timestamp::new(r.u64().map_err(|e| seg_decode_err(file, e))?);
    if min_ts > max_ts {
        return Err(corrupted(file, "json bitmap segment min_ts > max_ts"));
    }
    let lower_ts = Timestamp::new(r.u64().map_err(|e| seg_decode_err(file, e))?);
    let row_count = r.u64().map_err(|e| seg_decode_err(file, e))?;
    let path_count = r.u64().map_err(|e| seg_decode_err(file, e))?;
    let value_count = r.u64().map_err(|e| seg_decode_err(file, e))?;
    let mut meta_guard = rizzdb_core::MemoryGuard::empty(Arc::clone(memory), MemoryClass::Query);
    let live_ins = crate::segment::container::get_candidates_guarded(
        &mut r,
        file,
        memory,
        MemoryClass::Query,
        &mut meta_guard,
    )?;
    let live_del = crate::segment::container::get_candidates_guarded(
        &mut r,
        file,
        memory,
        MemoryClass::Query,
        &mut meta_guard,
    )?;
    let overflow_any_add = crate::segment::container::get_candidates_guarded(
        &mut r,
        file,
        memory,
        MemoryClass::Query,
        &mut meta_guard,
    )?;
    let overflow_any_del = crate::segment::container::get_candidates_guarded(
        &mut r,
        file,
        memory,
        MemoryClass::Query,
        &mut meta_guard,
    )?;
    let dirty_by_ts = crate::segment::container::get_dirty_by_ts_guarded(
        &mut r,
        file,
        memory,
        MemoryClass::Query,
        false,
        &mut meta_guard,
    )?;
    let parse_block_dir = |r: &mut Reader<'_>, guard: &mut rizzdb_core::MemoryGuard| {
        get_key_block_dir(
            r,
            file,
            data_start,
            data_end,
            guard,
            |r| get_json_key(file, r),
            |r, offset, len, first_key, last_key| {
                let type_mask = r.u8().map_err(|e| seg_decode_err(file, e))?;
                let entry_count = r.u32().map_err(|e| seg_decode_err(file, e))?;
                let row_sum = r.u64().map_err(|e| seg_decode_err(file, e))?;
                Ok((
                    entry_count,
                    JsonBlockDirEntry {
                        offset,
                        len,
                        first_key,
                        last_key,
                        type_mask,
                        entry_count,
                        row_sum,
                    },
                ))
            },
            |e: &JsonBlockDirEntry| {
                (std::mem::size_of::<JsonBlockDirEntry>() as u64)
                    .saturating_add(e.first_key.heap_bytes())
                    .saturating_add(e.last_key.heap_bytes())
            },
        )
    };
    let add_blocks = parse_block_dir(&mut r, &mut meta_guard)?;
    let del_blocks = parse_block_dir(&mut r, &mut meta_guard)?;
    if is_base && (!del_blocks.is_empty() || !live_del.is_empty() || !overflow_any_del.is_empty()) {
        return Err(corrupted(
            file,
            "base json bitmap segment must not have del streams",
        ));
    }
    if r.remaining() != 0 {
        return Err(corrupted(
            file,
            "trailing bytes in json bitmap segment metadata",
        ));
    }
    Ok(JsonSegmentMeta {
        index,
        table,
        column,
        is_base,
        min_ts,
        max_ts,
        lower_ts,
        row_count,
        path_count,
        value_count,
        live_ins,
        live_del,
        overflow_any_add,
        overflow_any_del,
        dirty_by_ts,
        add_blocks,
        del_blocks,
    })
}
