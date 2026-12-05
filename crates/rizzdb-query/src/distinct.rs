//! The values a `DISTINCT` aggregate has seen (`COUNT(DISTINCT x)`, `SUM`, `AVG`): per
//! aggregate, the set of (group, value) pairs, so that only a pair's first row is folded.
//!
//! A value is a 64-bit key: an integer itself, any other value its number in the order of
//! first appearance (strings and other values are kept once, not once per group). The set's
//! memory is charged to the query's budget as it grows.

use std::sync::Arc;

use rizzdb_core::{Column, ColumnVec, Value};

use crate::kernels::FxMap;

/// The bytes charged per (group, value) pair: its entry and the table's spare room.
const PAIR_BYTES: usize = 32;
/// The bytes charged per kept value besides its own: its entry in the value table.
const VALUE_BYTES: usize = 48;

/// One `DISTINCT` aggregate's seen values.
#[derive(Default)]
pub(crate) struct Distinct {
    /// The (group, value key) pairs seen.
    seen: FxMap<(u32, u64), ()>,
    /// The number of each string seen.
    texts: FxMap<Arc<str>, u64>,
    /// The number of each value seen that is neither an integer nor a string.
    values: FxMap<Value, u64>,
}

impl Distinct {
    /// Of the selected `rows` of `col` and their groups, the rows that hold a (group, value)
    /// pair for the first time, in order, with their groups. NULL slots are left out.
    pub(crate) fn first_rows(
        &mut self,
        col: &Column,
        rows: &[usize],
        group: &[u32],
    ) -> (Vec<usize>, Vec<u32>) {
        let valid = col.validity();
        let mut out = (Vec::new(), Vec::new());
        let mut keep = |seen: &mut FxMap<(u32, u64), ()>, r: usize, g: u32, key: u64| {
            if seen.insert((g, key), ()).is_none() {
                crate::budget::charge(PAIR_BYTES);
                out.0.push(r);
                out.1.push(g);
            }
        };
        match col.data() {
            ColumnVec::Int64(v) => {
                for (&r, &g) in rows.iter().zip(group) {
                    if valid[r] {
                        keep(&mut self.seen, r, g, v[r].cast_unsigned());
                    }
                }
            }
            ColumnVec::Text(v) => {
                for (&r, &g) in rows.iter().zip(group) {
                    if valid[r] {
                        let key = text_key(&mut self.texts, &v[r]);
                        keep(&mut self.seen, r, g, key);
                    }
                }
            }
            ColumnVec::Dict(d) => {
                // A code's string is looked up once in the batch: 0 not yet, else 1 + key.
                let mut by_code = vec![0u64; d.dict.len() + d.extra().len()];
                for (&r, &g) in rows.iter().zip(group) {
                    if valid[r] {
                        let known = &mut by_code[d.codes[r] as usize];
                        if *known == 0 {
                            *known = 1 + text_key(&mut self.texts, d.string(d.codes[r]));
                        }
                        keep(&mut self.seen, r, g, *known - 1);
                    }
                }
            }
            _ => {
                for (&r, &g) in rows.iter().zip(group) {
                    if valid[r] {
                        let next = self.values.len() as u64;
                        let key = *self.values.entry(col.get(r)).or_insert_with_key(|v| {
                            crate::budget::charge(VALUE_BYTES + crate::budget::value_bytes(v));
                            next
                        });
                        keep(&mut self.seen, r, g, key);
                    }
                }
            }
        }
        out
    }
}

/// The number of string `s`, a new one if it is new.
fn text_key(texts: &mut FxMap<Arc<str>, u64>, s: &Arc<str>) -> u64 {
    if let Some(key) = texts.get(s.as_ref()) {
        return *key;
    }
    let key = texts.len() as u64;
    crate::budget::charge(VALUE_BYTES + s.len());
    texts.insert(s.clone(), key);
    key
}
