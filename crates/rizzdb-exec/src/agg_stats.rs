//! Memory-metered aggregate state for statistical aggregates (`STDDEV_SAMP`/`STDDEV`,
//! `STDDEV_POP`, `VAR_SAMP`/`VARIANCE`, `VAR_POP`) and ordered-set percentile aggregates
//! (`PERCENTILE_CONT`, `PERCENTILE_DISC`) (`ADR-0062`, `ADR-0080`).

use std::cmp::Ordering;

use rizzdb_core::ast::Order;
use rizzdb_core::query_memory::value_bytes;
use rizzdb_core::{
    ArrayElemType, ArrayVal, DataType, Error, FoldSet, QueryErrorKind, Result, SqlSetKey, Value,
};

use crate::agg::Charge;
use crate::funcs::MAX_SCALAR_STRING_BYTES;

/// Which statistical moment a [`StatsAggState`] computes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StatsKind {
    StddevSamp,
    StddevPop,
    VarSamp,
    VarPop,
}

/// Welford online accumulator for `STDDEV_SAMP`, `STDDEV_POP`, `VAR_SAMP`, and `VAR_POP`,
/// with optional `DISTINCT` deduplication.
#[derive(Clone, Debug)]
pub(crate) struct StatsAggState {
    kind: StatsKind,
    distinct: Option<FoldSet<SqlSetKey>>,
    n: u64,
    mean: f64,
    m2: f64,
    has_non_finite: bool,
}

impl StatsAggState {
    pub(crate) fn new_with_seed(kind: StatsKind, distinct: bool, seed: (u64, u64)) -> Self {
        Self {
            kind,
            distinct: distinct.then(|| FoldSet::with_seed(seed)),
            n: 0,
            mean: 0.0,
            m2: 0.0,
            has_non_finite: false,
        }
    }

    pub(crate) fn push(&mut self, val: Value, mem: &mut dyn Charge) -> Result<()> {
        if val == Value::Null {
            return Ok(());
        }
        let x = val.numeric_to_f64().ok_or_else(|| {
            Error::query_error(
                QueryErrorKind::DatatypeMismatch,
                format!(
                    "statistical aggregate cannot accept {:?}",
                    DataType::of_literal(&val)
                ),
            )
        })?;
        if let Some(set) = &mut self.distinct {
            let key = SqlSetKey(val);
            if set.contains(&key) {
                return Ok(());
            }
            if mem.metered() {
                mem.charge(value_bytes(&key.0).saturating_add(16))?;
            }
            set.insert(key);
        }
        self.n += 1;
        if !x.is_finite() {
            self.has_non_finite = true;
            self.mean = f64::NAN;
            self.m2 = f64::NAN;
            return Ok(());
        }
        if !self.has_non_finite {
            let delta = x - self.mean;
            self.mean += delta / (self.n as f64);
            let delta2 = x - self.mean;
            self.m2 += delta * delta2;
        }
        Ok(())
    }

    pub(crate) fn prepare_finish(&mut self) -> usize {
        self.distinct.take().map_or(0, |set| {
            set.iter()
                .map(|k| value_bytes(&k.0).saturating_add(16))
                .sum()
        })
    }

    pub(crate) fn pre_finish_free_bytes(&self) -> usize {
        self.distinct.as_ref().map_or(0, |set| {
            set.iter()
                .map(|k| value_bytes(&k.0).saturating_add(16))
                .sum()
        })
    }

    pub(crate) fn held_bytes(&self) -> usize {
        self.pre_finish_free_bytes()
    }

    pub(crate) fn finish_value(&self) -> Result<Value> {
        let var = match self.kind {
            StatsKind::StddevSamp | StatsKind::VarSamp => {
                if self.n <= 1 {
                    return Ok(Value::Null);
                }
                if self.has_non_finite {
                    f64::NAN
                } else {
                    (self.m2 / ((self.n - 1) as f64)).max(0.0)
                }
            }
            StatsKind::StddevPop | StatsKind::VarPop => {
                if self.n == 0 {
                    return Ok(Value::Null);
                }
                if self.has_non_finite {
                    f64::NAN
                } else if self.n == 1 {
                    0.0
                } else {
                    (self.m2 / (self.n as f64)).max(0.0)
                }
            }
        };
        let out = match self.kind {
            StatsKind::StddevSamp | StatsKind::StddevPop => var.sqrt(),
            StatsKind::VarSamp | StatsKind::VarPop => var,
        };
        Ok(Value::float(out))
    }
}

/// Ordered-set aggregate state for `PERCENTILE_CONT` and `PERCENTILE_DISC`.
#[derive(Clone, Debug)]
pub(crate) struct PercentileAggState {
    pub(crate) continuous: bool,
    pub(crate) order: Order,
    pub(crate) out_elem_type: Option<DataType>,
    pub(crate) fraction: Option<Value>,
    pub(crate) values: Vec<Value>,
    pub(crate) sorted: bool,
}

impl PercentileAggState {
    pub(crate) fn new(continuous: bool, order: Order, out_elem_type: Option<DataType>) -> Self {
        Self {
            continuous,
            order,
            out_elem_type,
            fraction: None,
            values: Vec::new(),
            sorted: false,
        }
    }

    pub(crate) fn set_fraction_if_unset(&mut self, frac: Value) {
        if self.fraction.is_none() {
            self.fraction = Some(frac);
        }
    }

    pub(crate) fn push(&mut self, val: Value, frac: Value, mem: &mut dyn Charge) -> Result<()> {
        self.set_fraction_if_unset(frac);
        if val == Value::Null {
            return Ok(());
        }
        if mem.metered() {
            mem.charge(value_bytes(&val).saturating_add(std::mem::size_of::<Value>()))?;
        }
        self.values.push(val);
        self.sorted = false;
        Ok(())
    }

    pub(crate) fn prepare_finish(&mut self) -> usize {
        if !self.sorted && self.values.len() > 1 {
            let order = self.order;
            self.values.sort_by(|a, b| cmp_ordered_val(a, b, order));
            self.sorted = true;
        }
        0
    }

    pub(crate) fn held_bytes(&self) -> usize {
        self.values.iter().fold(0usize, |acc, v| {
            acc.saturating_add(value_bytes(v))
                .saturating_add(std::mem::size_of::<Value>())
        })
    }

    pub(crate) fn finish_charge_bytes(&self) -> usize {
        if let Some(Value::Array(a)) = &self.fraction {
            a.cardinality().saturating_mul(32)
        } else {
            0
        }
    }

    pub(crate) fn finish(mut self, mem: &mut dyn Charge) -> Result<Value> {
        if !self.sorted && self.values.len() > 1 {
            let order = self.order;
            self.values.sort_by(|a, b| cmp_ordered_val(a, b, order));
            self.sorted = true;
        }
        eval_percentile_slice(
            &self.values,
            self.fraction.as_ref(),
            self.continuous,
            self.out_elem_type,
            mem,
        )
    }

    pub(crate) fn finish_cloned(&self, mem: &mut dyn Charge) -> Result<Value> {
        if self.sorted || self.values.len() <= 1 {
            return eval_percentile_slice(
                &self.values,
                self.fraction.as_ref(),
                self.continuous,
                self.out_elem_type,
                mem,
            );
        }
        if mem.metered() {
            mem.charge(
                self.values
                    .len()
                    .saturating_mul(std::mem::size_of::<usize>()),
            )?;
        }
        let mut idxs: Vec<usize> = (0..self.values.len()).collect();
        let order = self.order;
        idxs.sort_by(|&a, &b| cmp_ordered_val(&self.values[a], &self.values[b], order));
        let sorted: Vec<Value> = idxs.into_iter().map(|i| self.values[i].clone()).collect();
        eval_percentile_slice(
            &sorted,
            self.fraction.as_ref(),
            self.continuous,
            self.out_elem_type,
            mem,
        )
    }
}

fn cmp_ordered_val(a: &Value, b: &Value, order: Order) -> Ordering {
    let base = a.sql_cmp_mixed(b).ok().flatten().unwrap_or(Ordering::Equal);
    if order.is_desc() {
        base.reverse()
    } else {
        base
    }
}

fn parse_fraction_f64(v: &Value) -> Result<f64> {
    let p = v.numeric_to_f64().ok_or_else(|| {
        Error::query_error(
            QueryErrorKind::DatatypeMismatch,
            format!(
                "percentile fraction must be numeric, got {:?}",
                DataType::of_literal(v)
            ),
        )
    })?;
    if !(0.0..=1.0).contains(&p) {
        return Err(Error::NumericOverflow);
    }
    Ok(p)
}

#[derive(Clone, Copy, Debug)]
struct PctTarget {
    first: usize,
    second: usize,
    prop: f64,
    idx: usize,
    is_null: bool,
}

fn compute_target(p: f64, n: usize, continuous: bool, idx: usize) -> PctTarget {
    if continuous {
        let pos = p * ((n - 1) as f64);
        let lo = (pos.floor() as usize).min(n - 1);
        let hi = (pos.ceil() as usize).min(n - 1);
        let prop = pos - (lo as f64);
        PctTarget {
            first: lo,
            second: hi,
            prop,
            idx,
            is_null: false,
        }
    } else {
        let k = (p * (n as f64)).ceil() as usize;
        let row = k.saturating_sub(1).min(n - 1);
        PctTarget {
            first: row,
            second: row,
            prop: 0.0,
            idx,
            is_null: false,
        }
    }
}

fn lerp_values(lo: &Value, hi: &Value, prop: f64, continuous: bool) -> Result<Value> {
    if !continuous {
        return Ok(lo.clone());
    }
    if let (Some(a), Some(b)) = (lo.as_interval(), hi.as_interval()) {
        if prop == 0.0 {
            return Ok(Value::from_interval(a));
        }
        let diff = b.checked_sub(a)?;
        let scaled = diff.checked_mul_f64(prop)?;
        return Ok(Value::from_interval(scaled.checked_add(a)?));
    }
    let a = lo.numeric_to_f64().ok_or_else(|| {
        Error::query_error(
            QueryErrorKind::DatatypeMismatch,
            format!(
                "percentile_cont requires numeric or interval input, got {:?}",
                DataType::of_literal(lo)
            ),
        )
    })?;
    if prop == 0.0 {
        return Ok(Value::float(a));
    }
    let b = hi.numeric_to_f64().ok_or_else(|| {
        Error::query_error(
            QueryErrorKind::DatatypeMismatch,
            format!(
                "percentile_cont requires numeric or interval input, got {:?}",
                DataType::of_literal(hi)
            ),
        )
    })?;
    Ok(Value::float(a + prop * (b - a)))
}

enum ParsedFraction {
    Null,
    Scalar(f64),
    Array {
        dims: Vec<usize>,
        lbounds: Vec<i32>,
        elems: Vec<Option<f64>>,
    },
}

fn decode_fraction(
    frac: Option<&Value>,
    n: usize,
    mem: &mut dyn Charge,
    rc: Option<&dyn rizzdb_core::ctx::Resources>,
) -> Result<ParsedFraction> {
    let Some(frac) = frac else {
        return Ok(ParsedFraction::Null);
    };
    let noop_cancel = || Ok(());
    let mut cancel_fn = || match rc {
        Some(r) => r.check_cancel(),
        None => noop_cancel(),
    };
    let mut reserve_fn = |bytes: usize| {
        if mem.metered() {
            mem.charge(bytes)?;
        }
        Ok(())
    };
    match frac {
        Value::Null => Ok(ParsedFraction::Null),
        Value::Array(arr) => {
            if n == 0 {
                return Ok(ParsedFraction::Null);
            }
            let raw = arr.decode_values_with_hooks(&mut cancel_fn, &mut reserve_fn)?;
            let mut elems = Vec::with_capacity(raw.len().min(4096));
            for v in raw {
                if v == Value::Null {
                    elems.push(None);
                } else {
                    elems.push(Some(parse_fraction_f64(&v)?));
                }
            }
            Ok(ParsedFraction::Array {
                dims: arr.dims(),
                lbounds: arr.lbounds(),
                elems,
            })
        }
        Value::Text(s) if s.starts_with('{') => {
            if n == 0 {
                return Ok(ParsedFraction::Null);
            }
            let arr = ArrayVal::parse_pg_text_with_hooks(
                ArrayElemType::Float64,
                s,
                &rizzdb_core::TimeZone::UTC,
                &|_| None,
                &mut cancel_fn,
                &mut reserve_fn,
            )?;
            let raw = arr.decode_values_with_hooks(&mut cancel_fn, &mut reserve_fn)?;
            let mut elems = Vec::with_capacity(raw.len().min(4096));
            for v in raw {
                if v == Value::Null {
                    elems.push(None);
                } else {
                    elems.push(Some(parse_fraction_f64(&v)?));
                }
            }
            Ok(ParsedFraction::Array {
                dims: arr.dims(),
                lbounds: arr.lbounds(),
                elems,
            })
        }
        other => {
            // Scalar fraction validates range [0, 1] even on empty input, matching PostgreSQL.
            let p = parse_fraction_f64(other)?;
            Ok(ParsedFraction::Scalar(p))
        }
    }
}

fn build_output_array(
    out_elem_type: Option<DataType>,
    continuous: bool,
    dims: &[usize],
    lbounds: &[i32],
    vals: &[Value],
    mem: &mut dyn Charge,
) -> Result<Value> {
    let elem = out_elem_type
        .and_then(|dt| match dt {
            DataType::Array(e) => Some(e),
            other => ArrayElemType::from_data_type(other),
        })
        .unwrap_or_else(|| {
            if continuous {
                if vals.iter().any(|v| v.as_interval().is_some()) {
                    ArrayElemType::Interval
                } else {
                    ArrayElemType::Float64
                }
            } else {
                crate::funcs::infer_array_elem_type(vals)
            }
        });
    if vals.is_empty() {
        return Ok(Value::Array(ArrayVal::empty(elem)));
    }
    let arr = ArrayVal::from_values(elem, dims, lbounds, vals)?;
    if arr.byte_len() > MAX_SCALAR_STRING_BYTES {
        return Err(Error::MemoryBudgetExceeded {
            used: arr.byte_len(),
            budget: MAX_SCALAR_STRING_BYTES,
        });
    }
    if mem.metered() && arr.byte_len() > 0 {
        mem.charge(arr.byte_len())?;
    }
    Ok(Value::Array(arr))
}

fn eval_percentile_slice(
    sorted: &[Value],
    fraction: Option<&Value>,
    continuous: bool,
    out_elem_type: Option<DataType>,
    mem: &mut dyn Charge,
) -> Result<Value> {
    let n = sorted.len();
    match decode_fraction(fraction, n, mem, None)? {
        ParsedFraction::Null => Ok(Value::Null),
        ParsedFraction::Scalar(p) => {
            if n == 0 {
                return Ok(Value::Null);
            }
            let t = compute_target(p, n, continuous, 0);
            lerp_values(&sorted[t.first], &sorted[t.second], t.prop, continuous)
        }
        ParsedFraction::Array {
            dims,
            lbounds,
            elems,
        } => {
            if n == 0 {
                return Ok(Value::Null);
            }
            if elems.is_empty() {
                return build_output_array(out_elem_type, continuous, &[], &[], &[], mem);
            }
            let mut out = Vec::with_capacity(elems.len());
            for p_opt in elems {
                match p_opt {
                    None => out.push(Value::Null),
                    Some(p) => {
                        let t = compute_target(p, n, continuous, 0);
                        out.push(lerp_values(
                            &sorted[t.first],
                            &sorted[t.second],
                            t.prop,
                            continuous,
                        )?);
                    }
                }
            }
            build_output_array(out_elem_type, continuous, &dims, &lbounds, &out, mem)
        }
    }
}

/// Evaluates `PERCENTILE_CONT` or `PERCENTILE_DISC` over a pre-sorted single-column spill file
/// of `n` non-null values in one sequential `O(1)`-RAM pass (`ADR-0080`).
pub(crate) fn finish_percentile_from_sorted_spill(
    sf: &rizzdb_txn::SpillFile,
    n: usize,
    fraction: Option<&Value>,
    continuous: bool,
    out_elem_type: Option<DataType>,
    rc: &dyn rizzdb_core::ctx::Resources,
    mem: &mut dyn Charge,
) -> Result<Value> {
    let parsed = decode_fraction(fraction, n, mem, Some(rc))?;
    let (is_array, dims, lbounds, mut targets) = match parsed {
        ParsedFraction::Null => return Ok(Value::Null),
        ParsedFraction::Scalar(p) => {
            if n == 0 {
                return Ok(Value::Null);
            }
            (
                false,
                Vec::new(),
                Vec::new(),
                vec![compute_target(p, n, continuous, 0)],
            )
        }
        ParsedFraction::Array {
            dims,
            lbounds,
            elems,
        } => {
            if n == 0 {
                return Ok(Value::Null);
            }
            if elems.is_empty() {
                return build_output_array(out_elem_type, continuous, &[], &[], &[], mem);
            }
            let targets = elems
                .into_iter()
                .enumerate()
                .map(|(idx, p_opt)| match p_opt {
                    None => PctTarget {
                        first: 0,
                        second: 0,
                        prop: 0.0,
                        idx,
                        is_null: true,
                    },
                    Some(p) => compute_target(p, n, continuous, idx),
                })
                .collect();
            (true, dims, lbounds, targets)
        }
    };

    targets.sort_by_key(|t| (t.is_null, t.first, t.second));
    let mut results = vec![Value::Null; targets.len()];

    struct SortedSpillCursor<'r> {
        reader: rizzdb_txn::SpillReader,
        rc: &'r dyn rizzdb_core::ctx::Resources,
        cur_idx: Option<usize>,
        cur_val: Option<Value>,
        next_val: Option<Value>,
    }

    impl SortedSpillCursor<'_> {
        fn advance_to(&mut self, want: usize) -> Result<Value> {
            loop {
                if let Some(ci) = self.cur_idx
                    && ci == want
                {
                    return Ok(self.cur_val.clone().expect("advanced"));
                }
                if let Some(nv) = self.next_val.take() {
                    let next_i = self.cur_idx.map_or(0, |c| c + 1);
                    self.cur_val = Some(nv);
                    self.cur_idx = Some(next_i);
                    continue;
                }
                self.rc.check_cancel()?;
                let Some(row) = self.reader.next_row()? else {
                    return Err(Error::io(
                        "read",
                        "percentile_spill",
                        "sorted percentile spill file ended early",
                    ));
                };
                let next_i = self.cur_idx.map_or(0, |c| c + 1);
                self.cur_val = row.into_iter().next();
                self.cur_idx = Some(next_i);
            }
        }

        fn next_neighbor(&mut self) -> Result<Value> {
            if let Some(v) = &self.next_val {
                return Ok(v.clone());
            }
            self.rc.check_cancel()?;
            let Some(row) = self.reader.next_row()? else {
                return Err(Error::io(
                    "read",
                    "percentile_spill",
                    "sorted percentile spill file missing interpolation neighbor",
                ));
            };
            let v = row.into_iter().next().unwrap_or(Value::Null);
            self.next_val = Some(v.clone());
            Ok(v)
        }
    }

    let mut cursor = SortedSpillCursor {
        reader: sf.reader()?,
        rc,
        cur_idx: None,
        cur_val: None,
        next_val: None,
    };

    for t in &targets {
        if t.is_null {
            results[t.idx] = Value::Null;
            continue;
        }
        let lo = cursor.advance_to(t.first)?;
        if t.first == t.second {
            results[t.idx] = lerp_values(&lo, &lo, 0.0, continuous)?;
        } else {
            let hi = cursor.next_neighbor()?;
            results[t.idx] = lerp_values(&lo, &hi, t.prop, continuous)?;
        }
    }

    if is_array {
        build_output_array(out_elem_type, continuous, &dims, &lbounds, &results, mem)
    } else {
        Ok(results.into_iter().next().unwrap_or(Value::Null))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct CapCharge {
        budget: usize,
        used: usize,
    }
    impl Charge for CapCharge {
        fn metered(&self) -> bool {
            true
        }
        fn charge(&mut self, bytes: usize) -> Result<()> {
            let next = self.used.saturating_add(bytes);
            if next > self.budget {
                return Err(Error::MemoryBudgetExceeded {
                    used: next,
                    budget: self.budget,
                });
            }
            self.used = next;
            Ok(())
        }
    }

    #[test]
    fn decode_fraction_charges_array_decoding() {
        let arr = Value::Array(
            ArrayVal::from_values(
                ArrayElemType::Float64,
                &[16],
                &[1],
                &vec![Value::Float64(rizzdb_core::F64::new(0.5)); 16],
            )
            .unwrap(),
        );
        let mut tight = CapCharge {
            budget: 64,
            used: 0,
        };
        assert!(matches!(
            decode_fraction(Some(&arr), 10, &mut tight, None),
            Err(Error::MemoryBudgetExceeded { .. })
        ));

        let text_arr = Value::text("{0.1,0.2,0.3,0.4,0.5,0.6,0.7,0.8}");
        let mut tight_text = CapCharge {
            budget: 64,
            used: 0,
        };
        assert!(matches!(
            decode_fraction(Some(&text_arr), 10, &mut tight_text, None),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
    }
}
