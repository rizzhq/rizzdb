//! Memory-metered collection aggregate states for `ARRAY_AGG` and `STRING_AGG`
//! (`ADR-0062`, `ADR-0080`).

use rizzdb_core::ast::Order;
use rizzdb_core::query_memory::value_bytes;
use rizzdb_core::{ArrayElemType, DataType, Error, FoldSet, Result, SqlSetKey, Value};

use crate::agg::{Charge, cmp_order_keys};
use crate::funcs::MAX_SCALAR_STRING_BYTES;

fn invalid(message: impl Into<String>) -> Error {
    Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
        message: message.into(),
    }
}

fn array_elem_from_input(dt: DataType) -> Option<ArrayElemType> {
    match dt {
        DataType::Array(e) => Some(e),
        other => ArrayElemType::from_data_type(other),
    }
}

/// State for `ARRAY_AGG([DISTINCT] expr [ORDER BY ...])`.
#[derive(Clone, Debug)]
pub(crate) struct ArrayAggState {
    pub(crate) distinct: Option<FoldSet<SqlSetKey>>,
    pub(crate) order: Vec<Order>,
    pub(crate) items: Vec<(Value, Vec<Value>)>,
    pub(crate) elem_is_array: bool,
    pub(crate) elem_type: Option<ArrayElemType>,
}

impl ArrayAggState {
    pub(crate) fn new_with_seed(distinct: bool, order: Vec<Order>, seed: (u64, u64)) -> Self {
        Self {
            distinct: distinct.then(|| FoldSet::with_seed(seed)),
            order,
            items: Vec::new(),
            elem_is_array: false,
            elem_type: None,
        }
    }

    pub(crate) fn set_input_type(&mut self, ty: Option<DataType>) {
        self.elem_is_array = ty.is_some_and(DataType::is_array);
        self.elem_type = ty.and_then(array_elem_from_input);
    }

    pub(crate) fn push_ordered(
        &mut self,
        val: Value,
        keys: Vec<Value>,
        mem: &mut dyn Charge,
    ) -> Result<()> {
        let metered = mem.metered();
        let distinct_key = if let Some(set) = &self.distinct {
            let key = SqlSetKey(val.clone());
            if set.contains(&key) {
                return Ok(());
            }
            Some(key)
        } else {
            None
        };
        if metered {
            let mut bytes = value_bytes(&val) + 32;
            if distinct_key.is_some() {
                bytes = bytes.saturating_add(value_bytes(&val) + 16);
            }
            for k in &keys {
                bytes = bytes.saturating_add(value_bytes(k) + 8);
            }
            mem.charge(bytes)?;
        }
        if let (Some(set), Some(key)) = (&mut self.distinct, distinct_key) {
            set.insert(key);
        }
        self.items.push((val, keys));
        Ok(())
    }

    pub(crate) fn prepare_finish(&mut self) -> usize {
        let mut freed = self.distinct.take().map_or(0, |set| {
            set.iter()
                .map(|k| value_bytes(&k.0).saturating_add(16))
                .sum()
        });
        if !self.order.is_empty() && self.items.iter().any(|(_, keys)| !keys.is_empty()) {
            self.items
                .sort_by(|a, b| cmp_order_keys(&a.1, &b.1, &self.order));
            for (_, keys) in &mut self.items {
                for k in keys.iter() {
                    freed = freed.saturating_add(value_bytes(k).saturating_add(8));
                }
                *keys = Vec::new();
            }
        }
        freed
    }

    pub(crate) fn pre_finish_free_bytes(&self) -> usize {
        let mut freed = self.distinct.as_ref().map_or(0, |set| {
            set.iter()
                .map(|k| value_bytes(&k.0).saturating_add(16))
                .sum()
        });
        if !self.order.is_empty() {
            for (_, keys) in &self.items {
                for k in keys {
                    freed = freed.saturating_add(value_bytes(k).saturating_add(8));
                }
            }
        }
        freed
    }

    pub(crate) fn held_bytes(&self) -> usize {
        let mut total = self.distinct.as_ref().map_or(0, |set| {
            set.iter()
                .map(|k| value_bytes(&k.0).saturating_add(16))
                .sum()
        });
        for (v, keys) in &self.items {
            total = total.saturating_add(value_bytes(v).saturating_add(32));
            for k in keys {
                total = total.saturating_add(value_bytes(k).saturating_add(8));
            }
        }
        total
    }

    pub(crate) fn finish_charge_bytes(&self) -> usize {
        if self.items.is_empty() {
            return 0;
        }
        if self.elem_is_array || self.items.iter().any(|(v, _)| matches!(v, Value::Array(_))) {
            let mut total = 0usize;
            for (v, _) in &self.items {
                if let Value::Array(a) = v {
                    let elem_count: usize =
                        a.dims().into_iter().fold(1usize, usize::saturating_mul);
                    total = total
                        .saturating_add(a.byte_len())
                        .saturating_add(elem_count.saturating_mul(std::mem::size_of::<Value>()));
                } else if let Value::Text(s) = v {
                    total = total
                        .saturating_add(s.len().saturating_mul(2))
                        .saturating_add(std::mem::size_of::<Value>());
                }
            }
            total
        } else {
            self.items
                .iter()
                .fold(0usize, |acc, (v, _)| acc.saturating_add(value_bytes(v)))
        }
    }

    pub(crate) fn finish(mut self, mem: &mut dyn Charge) -> Result<Value> {
        if self.items.is_empty() {
            return Ok(Value::Null);
        }
        if !self.order.is_empty() && self.items.iter().any(|(_, keys)| !keys.is_empty()) {
            self.items
                .sort_by(|a, b| cmp_order_keys(&a.1, &b.1, &self.order));
        }
        let vals: Vec<Value> = self.items.into_iter().map(|(v, _)| v).collect();
        finish_array_agg_vals(vals, self.elem_is_array, self.elem_type, mem)
    }

    pub(crate) fn peek(&self, mem: &mut dyn Charge) -> Result<Value> {
        if self.items.is_empty() {
            return Ok(Value::Null);
        }
        if mem.metered() {
            let scratch = self
                .items
                .len()
                .saturating_mul(std::mem::size_of::<usize>() + std::mem::size_of::<Value>());
            if scratch > 0 {
                mem.charge(scratch)?;
            }
        }
        let mut idxs: Vec<usize> = (0..self.items.len()).collect();
        if !self.order.is_empty() {
            idxs.sort_by(|&a, &b| cmp_order_keys(&self.items[a].1, &self.items[b].1, &self.order));
        }
        let vals: Vec<Value> = idxs.into_iter().map(|i| self.items[i].0.clone()).collect();
        finish_array_agg_vals(vals, self.elem_is_array, self.elem_type, mem)
    }
}

fn finish_array_agg_vals(
    vals: Vec<Value>,
    elem_is_array: bool,
    elem_type: Option<ArrayElemType>,
    mem: &mut dyn Charge,
) -> Result<Value> {
    if elem_is_array || vals.iter().any(|v| matches!(v, Value::Array(_))) {
        let elem = elem_type
            .or_else(|| {
                vals.iter().find_map(|v| match v {
                    Value::Array(a) => Some(a.elem_type()),
                    _ => None,
                })
            })
            .unwrap_or(ArrayElemType::Text);
        let mut sub_dims: Option<Vec<usize>> = None;
        let mut sub_lbounds: Option<Vec<i32>> = None;
        let mut flat: Vec<Value> = Vec::new();
        let mut est_bytes = 0usize;
        for v in vals {
            let sub = match v {
                Value::Array(a) => a,
                Value::Null => {
                    return Err(invalid(
                        "cannot accumulate null arrays in multidimensional array_agg",
                    ));
                }
                Value::Text(s) => {
                    if est_bytes.saturating_add(s.len()) > MAX_SCALAR_STRING_BYTES {
                        return Err(Error::MemoryBudgetExceeded {
                            used: est_bytes.saturating_add(s.len()),
                            budget: MAX_SCALAR_STRING_BYTES,
                        });
                    }
                    mem.parse_pg_array_val(elem, &s)?
                }
                other => {
                    return Err(invalid(format!(
                        "cannot accumulate non-array {:?} in multidimensional array_agg",
                        DataType::of_literal(&other)
                    )));
                }
            };
            let d = sub.dims();
            let elem_count: usize = d.iter().copied().fold(1usize, usize::saturating_mul);
            if let Some(ref expected) = sub_dims {
                if *expected != d {
                    return Err(invalid(
                        "cannot accumulate arrays of different dimensionality",
                    ));
                }
            } else {
                sub_dims = Some(d);
                sub_lbounds = Some(sub.lbounds());
            }
            let sub_bytes = sub.byte_len();
            let flat_bytes = elem_count.saturating_mul(std::mem::size_of::<Value>());
            est_bytes = est_bytes.saturating_add(sub_bytes);
            if est_bytes > MAX_SCALAR_STRING_BYTES {
                return Err(Error::MemoryBudgetExceeded {
                    used: est_bytes,
                    budget: MAX_SCALAR_STRING_BYTES,
                });
            }
            if mem.metered() {
                let charge = sub_bytes.saturating_add(flat_bytes);
                if charge > 0 {
                    mem.charge(charge)?;
                }
            }
            flat.extend(sub.iter());
        }
        let inner_dims = sub_dims.unwrap_or_default();
        let inner_lbounds = sub_lbounds.unwrap_or_default();
        if inner_dims.is_empty() {
            return Ok(Value::Array(rizzdb_core::ArrayVal::empty(elem)));
        }
        let outer_len = flat.len() / inner_dims.iter().product::<usize>();
        let mut dims = Vec::with_capacity(1 + inner_dims.len());
        dims.push(outer_len);
        dims.extend_from_slice(&inner_dims);
        let mut lbounds = Vec::with_capacity(1 + inner_lbounds.len());
        lbounds.push(1);
        lbounds.extend_from_slice(&inner_lbounds);
        let arr = rizzdb_core::ArrayVal::from_values(elem, &dims, &lbounds, &flat)?;
        if arr.byte_len() > MAX_SCALAR_STRING_BYTES {
            return Err(Error::MemoryBudgetExceeded {
                used: arr.byte_len(),
                budget: MAX_SCALAR_STRING_BYTES,
            });
        }
        return Ok(Value::Array(arr));
    }
    let elem = elem_type.unwrap_or_else(|| crate::funcs::infer_array_elem_type(&vals));
    let target_dt = elem.to_data_type();
    // Pre-validate packed payload cap and charge transient `coerced` + `ArrayVal` buffer
    // BEFORE allocating `coerced` or calling `cast_scalar` (`ADR-0080`).
    let mut est_payload = 0usize;
    let mut charge = 0usize;
    for v in &vals {
        let item_payload = if *v == Value::Null {
            0
        } else {
            v.heap_bytes().max(1)
        };
        est_payload = est_payload.saturating_add(item_payload);
        if est_payload > MAX_SCALAR_STRING_BYTES {
            return Err(Error::MemoryBudgetExceeded {
                used: est_payload,
                budget: MAX_SCALAR_STRING_BYTES,
            });
        }
        if mem.metered() {
            charge = charge.saturating_add(value_bytes(v));
        }
    }
    if mem.metered() && charge > 0 {
        mem.charge(charge)?;
    }
    let mut coerced = Vec::with_capacity(vals.len());
    for v in vals {
        if v == Value::Null || target_dt.admits(&v) {
            coerced.push(v);
        } else {
            coerced.push(rizzdb_core::CastRegistry::cast_scalar_with_enums(
                v,
                target_dt,
                mem.time_zone(),
                Some(&|id| mem.enum_def(id)),
            )?);
        }
    }
    let arr = rizzdb_core::ArrayVal::from_1d(elem, &coerced)?;
    if arr.byte_len() > MAX_SCALAR_STRING_BYTES {
        return Err(Error::MemoryBudgetExceeded {
            used: arr.byte_len(),
            budget: MAX_SCALAR_STRING_BYTES,
        });
    }
    Ok(Value::Array(arr))
}

/// State for `STRING_AGG([DISTINCT] expr, delim [ORDER BY ...])`.
#[derive(Clone, Debug)]
pub(crate) struct StringAggState {
    pub(crate) distinct: Option<FoldSet<String>>,
    pub(crate) buf: Option<String>,
    pub(crate) order: Vec<Order>,
    pub(crate) ordered: Vec<(String, Option<String>, Vec<Value>)>,
}

impl StringAggState {
    pub(crate) fn new_with_seed(distinct: bool, order: Vec<Order>, seed: (u64, u64)) -> Self {
        Self {
            distinct: distinct.then(|| FoldSet::with_seed(seed)),
            buf: None,
            order,
            ordered: Vec::new(),
        }
    }

    pub(crate) fn push_ordered(
        &mut self,
        val: Value,
        delim: Value,
        keys: Vec<Value>,
        mem: &mut dyn Charge,
    ) -> Result<()> {
        if val == Value::Null {
            return Ok(());
        }
        let s = match val {
            Value::Text(t) => t.to_string(),
            other => other
                .try_format_text_with_enums(mem.time_zone(), &|id| mem.enum_def(id))?
                .ok_or_else(|| {
                    invalid(format!(
                        "STRING_AGG cannot convert {:?} to Text",
                        DataType::of_literal(&other)
                    ))
                })?,
        };
        let d = match delim {
            Value::Null => None,
            Value::Text(t) => Some(t.to_string()),
            other => Some(
                other
                    .try_format_text_with_enums(mem.time_zone(), &|id| mem.enum_def(id))?
                    .ok_or_else(|| {
                        invalid(format!(
                            "STRING_AGG delimiter cannot convert {:?} to Text",
                            DataType::of_literal(&other)
                        ))
                    })?,
            ),
        };
        if let Some(set) = self.distinct.as_ref()
            && set.contains(&s)
        {
            return Ok(());
        }
        let metered = mem.metered();
        let distinct_bytes = if metered && self.distinct.is_some() {
            s.len().saturating_add(40)
        } else {
            0
        };
        if !self.order.is_empty() {
            if metered {
                let mut bytes = distinct_bytes
                    .saturating_add(s.len())
                    .saturating_add(d.as_deref().map_or(0, str::len))
                    .saturating_add(48);
                for k in &keys {
                    bytes = bytes.saturating_add(value_bytes(k) + 8);
                }
                mem.charge(bytes)?;
            }
            if let Some(set) = &mut self.distinct {
                set.insert(s.clone());
            }
            self.ordered.push((s, d, keys));
            return Ok(());
        }
        match &mut self.buf {
            None => {
                if s.len() > MAX_SCALAR_STRING_BYTES {
                    return Err(Error::MemoryBudgetExceeded {
                        used: s.len(),
                        budget: MAX_SCALAR_STRING_BYTES,
                    });
                }
                if metered {
                    let charge = distinct_bytes.saturating_add(s.len());
                    if charge > 0 {
                        mem.charge(charge)?;
                    }
                }
                if let Some(set) = &mut self.distinct {
                    set.insert(s.clone());
                }
                self.buf = Some(s);
            }
            Some(out) => {
                let d_len = d.as_deref().map_or(0, str::len);
                let added = d_len.saturating_add(s.len());
                let projected = out.len().saturating_add(added);
                if projected > MAX_SCALAR_STRING_BYTES {
                    return Err(Error::MemoryBudgetExceeded {
                        used: projected,
                        budget: MAX_SCALAR_STRING_BYTES,
                    });
                }
                if metered {
                    let charge = distinct_bytes.saturating_add(added);
                    if charge > 0 {
                        mem.charge(charge)?;
                    }
                }
                if let Some(set) = &mut self.distinct {
                    set.insert(s.clone());
                }
                if let Some(dl) = d {
                    out.push_str(&dl);
                }
                out.push_str(&s);
            }
        }
        Ok(())
    }

    pub(crate) fn prepare_finish(&mut self) -> usize {
        let mut freed = self.distinct.take().map_or(0, |set| {
            set.iter().map(|s| s.len().saturating_add(40)).sum()
        });
        if !self.order.is_empty() && self.ordered.iter().any(|(_, _, keys)| !keys.is_empty()) {
            self.ordered
                .sort_by(|a, b| cmp_order_keys(&a.2, &b.2, &self.order));
            for (_, _, keys) in &mut self.ordered {
                for k in keys.iter() {
                    freed = freed.saturating_add(value_bytes(k).saturating_add(8));
                }
                *keys = Vec::new();
            }
        }
        freed
    }

    pub(crate) fn pre_finish_free_bytes(&self) -> usize {
        let mut freed = self.distinct.as_ref().map_or(0, |set| {
            set.iter().map(|s| s.len().saturating_add(40)).sum()
        });
        if !self.order.is_empty() {
            for (_, _, keys) in &self.ordered {
                for k in keys {
                    freed = freed.saturating_add(value_bytes(k).saturating_add(8));
                }
            }
        }
        freed
    }

    pub(crate) fn held_bytes(&self) -> usize {
        let mut total = self.distinct.as_ref().map_or(0, |set| {
            set.iter().map(|s| s.len().saturating_add(40)).sum()
        });
        if let Some(s) = &self.buf {
            total = total.saturating_add(s.len());
        }
        for (s, d, keys) in &self.ordered {
            total = total
                .saturating_add(s.len())
                .saturating_add(d.as_deref().map_or(0, str::len))
                .saturating_add(48);
            for k in keys {
                total = total.saturating_add(value_bytes(k).saturating_add(8));
            }
        }
        total
    }

    pub(crate) fn finish_charge_bytes(&self) -> usize {
        if !self.order.is_empty() && !self.ordered.is_empty() {
            self.ordered.iter().fold(0usize, |acc, (s, d, _)| {
                acc.saturating_add(s.len())
                    .saturating_add(d.as_deref().map_or(0, str::len))
            })
        } else {
            0
        }
    }

    pub(crate) fn finish(mut self, mem: &mut dyn Charge) -> Result<Value> {
        if !self.order.is_empty() {
            if self.ordered.is_empty() {
                return Ok(Value::Null);
            }
            if self.ordered.iter().any(|(_, _, keys)| !keys.is_empty()) {
                self.ordered
                    .sort_by(|a, b| cmp_order_keys(&a.2, &b.2, &self.order));
            }
            let mut total_len = 0usize;
            for (idx, (s, d, _)) in self.ordered.iter().enumerate() {
                let d_len = if idx > 0 {
                    d.as_deref().map_or(0, str::len)
                } else {
                    0
                };
                total_len = total_len.saturating_add(d_len).saturating_add(s.len());
                if total_len > MAX_SCALAR_STRING_BYTES {
                    return Err(Error::MemoryBudgetExceeded {
                        used: total_len,
                        budget: MAX_SCALAR_STRING_BYTES,
                    });
                }
            }
            if mem.metered() && total_len > 0 {
                mem.charge(total_len)?;
            }
            let mut out = String::with_capacity(total_len.min(MAX_SCALAR_STRING_BYTES));
            for (idx, (s, d, _)) in self.ordered.into_iter().enumerate() {
                if idx > 0
                    && let Some(dl) = d
                {
                    out.push_str(&dl);
                }
                out.push_str(&s);
            }
            return Ok(Value::text(&out));
        }
        Ok(self.buf.map_or(Value::Null, |s| Value::text(&s)))
    }

    pub(crate) fn peek(&self, mem: &mut dyn Charge) -> Result<Value> {
        if !self.order.is_empty() {
            if self.ordered.is_empty() {
                return Ok(Value::Null);
            }
            // Pre-validate total output length and charge BEFORE allocating `idxs`/`out`.
            let mut total_len = 0usize;
            for (s, d, _) in &self.ordered {
                total_len = total_len
                    .saturating_add(d.as_deref().map_or(0, str::len))
                    .saturating_add(s.len());
            }
            if let Some((_, first_d, _)) = self.ordered.first()
                && self.ordered.len() == 1
            {
                total_len = total_len.saturating_sub(first_d.as_deref().map_or(0, str::len));
            }
            if total_len > MAX_SCALAR_STRING_BYTES && self.ordered.len() <= 1 {
                return Err(Error::MemoryBudgetExceeded {
                    used: total_len,
                    budget: MAX_SCALAR_STRING_BYTES,
                });
            }
            let idx_bytes = if self.ordered.len() > 1 {
                self.ordered
                    .len()
                    .saturating_mul(std::mem::size_of::<usize>())
            } else {
                0
            };
            if mem.metered() && idx_bytes > 0 {
                mem.charge(idx_bytes)?;
            }
            let mut idxs: Vec<usize> = (0..self.ordered.len()).collect();
            idxs.sort_by(|&a, &b| {
                cmp_order_keys(&self.ordered[a].2, &self.ordered[b].2, &self.order)
            });
            let mut exact_len = 0usize;
            for (pos, &i) in idxs.iter().enumerate() {
                let (s, d, _) = &self.ordered[i];
                let d_len = if pos > 0 {
                    d.as_deref().map_or(0, str::len)
                } else {
                    0
                };
                exact_len = exact_len.saturating_add(d_len).saturating_add(s.len());
                if exact_len > MAX_SCALAR_STRING_BYTES {
                    return Err(Error::MemoryBudgetExceeded {
                        used: exact_len,
                        budget: MAX_SCALAR_STRING_BYTES,
                    });
                }
            }
            if mem.metered() && exact_len > 0 {
                mem.charge(exact_len)?;
            }
            let mut out = String::with_capacity(exact_len.min(MAX_SCALAR_STRING_BYTES));
            for (pos, &i) in idxs.iter().enumerate() {
                let (s, d, _) = &self.ordered[i];
                if pos > 0
                    && let Some(dl) = d
                {
                    out.push_str(dl);
                }
                out.push_str(s);
            }
            return Ok(Value::text(&out));
        }
        match &self.buf {
            None => Ok(Value::Null),
            Some(s) => {
                if s.len() > MAX_SCALAR_STRING_BYTES {
                    return Err(Error::MemoryBudgetExceeded {
                        used: s.len(),
                        budget: MAX_SCALAR_STRING_BYTES,
                    });
                }
                if mem.metered() && !s.is_empty() {
                    mem.charge(s.len())?;
                }
                Ok(Value::text(s))
            }
        }
    }
}
