//! Memory-metered aggregate state for `JSONB_AGG` / `JSON_AGG` and `JSONB_OBJECT_AGG` /
//! `JSON_OBJECT_AGG` (`ADR-0062`, `ADR-0080`).

use std::collections::BTreeMap;

use rizzdb_core::ast::Order;
use rizzdb_core::json::{
    MAX_JSON_NESTING_DEPTH, value_to_json_string, write_value_as_json_with_enums_max_depth,
};
use rizzdb_core::query_memory::value_bytes;
use rizzdb_core::{Error, FoldSet, Json, Result, SqlSetKey, Value};

use crate::agg::{Charge, cmp_order_keys};
use crate::funcs::MAX_SCALAR_STRING_BYTES;

/// State for `JSONB_AGG(expr [ORDER BY ...])` / `JSON_AGG(expr [ORDER BY ...])`, optionally
/// `DISTINCT`.
#[derive(Clone, Debug)]
pub(crate) struct JsonbAggState {
    pub(crate) distinct: Option<FoldSet<SqlSetKey>>,
    pub(crate) order: Vec<Order>,
    pub(crate) items: Vec<(Value, Vec<Value>)>,
}

impl JsonbAggState {
    pub(crate) fn new(distinct: bool, order: Vec<Order>) -> Self {
        Self::new_with_seed(distinct, order, (0, 0))
    }

    pub(crate) fn new_with_seed(distinct: bool, order: Vec<Order>, seed: (u64, u64)) -> Self {
        Self {
            distinct: distinct.then(|| FoldSet::with_seed(seed)),
            order,
            items: Vec::new(),
        }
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
            let mut need = value_bytes(&val).saturating_add(32);
            if let Some(dk) = &distinct_key {
                need = need.saturating_add(value_bytes(&dk.0).saturating_add(16));
            }
            for k in &keys {
                need = need.saturating_add(value_bytes(k).saturating_add(8));
            }
            mem.charge(need)?;
        }
        if let (Some(set), Some(dk)) = (&mut self.distinct, distinct_key) {
            set.insert(dk);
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
        self.items.iter().fold(2usize, |acc, (v, _)| {
            acc.saturating_add(value_bytes(v).max(8)).saturating_add(2)
        })
    }

    pub(crate) fn finish(mut self, mem: &mut dyn Charge) -> Result<Value> {
        if self.items.is_empty() {
            return Ok(Value::Null);
        }
        if !self.order.is_empty() && self.items.iter().any(|(_, keys)| !keys.is_empty()) {
            self.items
                .sort_by(|a, b| cmp_order_keys(&a.1, &b.1, &self.order));
        }
        encode_json_array_items(self.items.iter().map(|(v, _)| v), mem)
    }

    pub(crate) fn finish_cloned(&self, mem: &mut dyn Charge) -> Result<Value> {
        if self.items.is_empty() {
            return Ok(Value::Null);
        }
        let mut idxs: Vec<usize> = (0..self.items.len()).collect();
        if !self.order.is_empty() && self.items.iter().any(|(_, keys)| !keys.is_empty()) {
            idxs.sort_by(|&a, &b| cmp_order_keys(&self.items[a].1, &self.items[b].1, &self.order));
        }
        encode_json_array_items(idxs.into_iter().map(|i| &self.items[i].0), mem)
    }
}

fn encode_json_array_items<'a>(
    items: impl Iterator<Item = &'a Value>,
    mem: &mut dyn Charge,
) -> Result<Value> {
    let tz = mem.time_zone().clone();
    let metered = mem.metered();
    let mut out = String::from("[");
    let mut charged = 0usize;
    for (i, v) in items.enumerate() {
        let before = out.len();
        if i > 0 {
            out.push(',');
        }
        write_value_as_json_with_enums_max_depth(
            v,
            &tz,
            &|id| mem.enum_def(id),
            MAX_JSON_NESTING_DEPTH - 1,
            &mut out,
        )?;
        if out.len() > MAX_SCALAR_STRING_BYTES {
            return Err(Error::MemoryBudgetExceeded {
                used: out.len(),
                budget: MAX_SCALAR_STRING_BYTES,
            });
        }
        if metered {
            let delta = out.len().saturating_sub(before);
            charged = charged.saturating_add(delta);
            if charged >= 4096 {
                mem.charge(charged)?;
                charged = 0;
            }
        }
    }
    out.push(']');
    if metered && charged > 0 {
        mem.charge(charged)?;
    }
    let j = Json::parse(&out)?;
    Ok(Value::Json(j))
}

/// State for `JSONB_OBJECT_AGG(key, val [ORDER BY ...])` / `JSON_OBJECT_AGG(...)`.
#[derive(Clone, Debug)]
pub(crate) struct JsonbObjectAggState {
    pub(crate) order: Vec<Order>,
    pub(crate) entries: Vec<(String, Value, Vec<Value>)>,
}

impl JsonbObjectAggState {
    pub(crate) fn new(order: Vec<Order>) -> Self {
        Self {
            order,
            entries: Vec::new(),
        }
    }

    pub(crate) fn push_ordered(
        &mut self,
        key: Value,
        val: Value,
        keys: Vec<Value>,
        mem: &mut dyn Charge,
    ) -> Result<()> {
        let k_str = match key {
            Value::Null => {
                return Err(Error::InvalidParameterValue {
                    message: "field name must not be null".into(),
                });
            }
            Value::Text(s) => s.to_string(),
            Value::Array(_) | Value::Json(_) => {
                return Err(Error::InvalidParameterValue {
                    message: "key value must be scalar, not array, composite, or json".into(),
                });
            }
            other => other
                .try_format_text_with_enums(mem.time_zone(), &|id| mem.enum_def(id))?
                .unwrap_or_default(),
        };
        if mem.metered() {
            let mut need = k_str
                .len()
                .saturating_add(value_bytes(&val))
                .saturating_add(48);
            for k in &keys {
                need = need.saturating_add(value_bytes(k).saturating_add(8));
            }
            mem.charge(need)?;
        }
        self.entries.push((k_str, val, keys));
        Ok(())
    }

    pub(crate) fn prepare_finish(&mut self) -> usize {
        let mut freed = 0usize;
        if !self.order.is_empty() && self.entries.iter().any(|(_, _, keys)| !keys.is_empty()) {
            self.entries
                .sort_by(|a, b| cmp_order_keys(&a.2, &b.2, &self.order));
            for (_, _, keys) in &mut self.entries {
                for k in keys.iter() {
                    freed = freed.saturating_add(value_bytes(k).saturating_add(8));
                }
                *keys = Vec::new();
            }
        }
        freed
    }

    pub(crate) fn pre_finish_free_bytes(&self) -> usize {
        let mut freed = 0usize;
        if !self.order.is_empty() {
            for (_, _, keys) in &self.entries {
                for k in keys {
                    freed = freed.saturating_add(value_bytes(k).saturating_add(8));
                }
            }
        }
        freed
    }

    pub(crate) fn held_bytes(&self) -> usize {
        let mut total = 0usize;
        for (k, v, keys) in &self.entries {
            total = total
                .saturating_add(k.len())
                .saturating_add(value_bytes(v))
                .saturating_add(48);
            for ok in keys {
                total = total.saturating_add(value_bytes(ok).saturating_add(8));
            }
        }
        total
    }

    pub(crate) fn finish_charge_bytes(&self) -> usize {
        if self.entries.is_empty() {
            return 0;
        }
        self.entries.iter().fold(2usize, |acc, (k, v, _)| {
            acc.saturating_add(k.len())
                .saturating_add(value_bytes(v).max(8))
                .saturating_add(6)
        })
    }

    pub(crate) fn finish(mut self, mem: &mut dyn Charge) -> Result<Value> {
        if self.entries.is_empty() {
            return Ok(Value::Null);
        }
        if !self.order.is_empty() && self.entries.iter().any(|(_, _, keys)| !keys.is_empty()) {
            self.entries
                .sort_by(|a, b| cmp_order_keys(&a.2, &b.2, &self.order));
        }
        encode_json_object_entries(self.entries.iter().map(|(k, v, _)| (k.as_str(), v)), mem)
    }

    pub(crate) fn finish_cloned(&self, mem: &mut dyn Charge) -> Result<Value> {
        if self.entries.is_empty() {
            return Ok(Value::Null);
        }
        let mut idxs: Vec<usize> = (0..self.entries.len()).collect();
        if !self.order.is_empty() && self.entries.iter().any(|(_, _, keys)| !keys.is_empty()) {
            idxs.sort_by(|&a, &b| {
                cmp_order_keys(&self.entries[a].2, &self.entries[b].2, &self.order)
            });
        }
        encode_json_object_entries(
            idxs.into_iter()
                .map(|i| (self.entries[i].0.as_str(), &self.entries[i].1)),
            mem,
        )
    }
}

fn encode_json_object_entries<'a>(
    entries: impl Iterator<Item = (&'a str, &'a Value)>,
    mem: &mut dyn Charge,
) -> Result<Value> {
    let tz = mem.time_zone().clone();
    let metered = mem.metered();
    let mut map: BTreeMap<&'a str, &'a Value> = BTreeMap::new();
    for (k, v) in entries {
        map.insert(k, v);
    }
    let mut out = String::from("{");
    let mut charged = 0usize;
    for (i, (k, v)) in map.into_iter().enumerate() {
        let before = out.len();
        if i > 0 {
            out.push(',');
        }
        let k_json = value_to_json_string(&Value::text(k), &tz)?;
        out.push_str(&k_json);
        out.push(':');
        write_value_as_json_with_enums_max_depth(
            v,
            &tz,
            &|id| mem.enum_def(id),
            MAX_JSON_NESTING_DEPTH - 1,
            &mut out,
        )?;
        if out.len() > MAX_SCALAR_STRING_BYTES {
            return Err(Error::MemoryBudgetExceeded {
                used: out.len(),
                budget: MAX_SCALAR_STRING_BYTES,
            });
        }
        if metered {
            let delta = out.len().saturating_sub(before);
            charged = charged.saturating_add(delta);
            if charged >= 4096 {
                mem.charge(charged)?;
                charged = 0;
            }
        }
    }
    out.push('}');
    if metered && charged > 0 {
        mem.charge(charged)?;
    }
    let j = Json::parse(&out)?;
    Ok(Value::Json(j))
}
