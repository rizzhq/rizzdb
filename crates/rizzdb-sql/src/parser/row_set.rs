//! Materialized multi-column value set for `(e0, e1, ...) [NOT] IN (SELECT ...)` with exact
//! PostgreSQL 3-valued NULL semantics.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use core::cmp::Ordering;

use rizzdb_core::{DataType, Error, FoldSet, QueryErrorKind, Result, SqlSetKey, TimeZone, Value};

/// Evaluates 3-valued tuple equality `AND_i (lhs[i] = rhs[i])` in `tz`:
/// - `Ok(Some(false))` if any column compares definitively unequal (short-circuiting remaining
///   columns even if another column is `NULL`),
/// - `Ok(None)` (`NULL`) if no column is unequal and at least one column is `NULL`,
/// - `Ok(Some(true))` if every column compares equal.
pub fn eval_tuple_eq(lhs: &[Value], rhs: &[Value], tz: &TimeZone) -> Result<Option<bool>> {
    let mut saw_null = false;
    for (lv, rv) in lhs.iter().zip(rhs.iter()) {
        match lv.sql_cmp_mixed_in_tz(rv, tz)? {
            Some(Ordering::Equal) => {}
            Some(_) => return Ok(Some(false)),
            None => saw_null = true,
        }
    }
    Ok(if saw_null { None } else { Some(true) })
}

/// Deduplicated multi-column tuple set materialized from a multi-column `IN (SELECT ...)`
/// subquery.
#[derive(Debug)]
pub struct RowInValueSet {
    column_types: Vec<Option<DataType>>,
    complete_rows: Vec<Vec<Value>>,
    complete_set: FoldSet<Vec<SqlSetKey>>,
    partial_null_rows: Vec<Vec<Value>>,
    partial_null_set: FoldSet<Vec<SqlSetKey>>,
}

impl PartialEq for RowInValueSet {
    fn eq(&self, other: &Self) -> bool {
        self.column_types == other.column_types
            && self.complete_rows == other.complete_rows
            && self.partial_null_rows == other.partial_null_rows
    }
}

impl RowInValueSet {
    /// Creates an empty [`RowInValueSet`] with the default deterministic seed `(0, 0)`.
    pub fn new(column_types: Vec<Option<DataType>>) -> Self {
        Self::new_with_seed(column_types, (0, 0))
    }

    /// Creates an empty [`RowInValueSet`] keyed with `hash_seed` (`ADR-0105`).
    pub fn new_with_seed(column_types: Vec<Option<DataType>>, hash_seed: (u64, u64)) -> Self {
        Self {
            column_types,
            complete_rows: Vec::new(),
            complete_set: FoldSet::with_seed(hash_seed),
            partial_null_rows: Vec::new(),
            partial_null_set: FoldSet::with_seed(hash_seed),
        }
    }

    /// Inserts one tuple from the subquery; returns `true` iff a new distinct tuple was stored.
    pub fn insert(&mut self, row: Vec<Value>) -> bool {
        for (slot, val) in self.column_types.iter_mut().zip(&row) {
            if slot.is_none() && *val != Value::Null {
                *slot = DataType::of_literal(val);
            }
        }
        let has_null = row.contains(&Value::Null);
        let key: Vec<SqlSetKey> = row.iter().cloned().map(SqlSetKey).collect();
        if has_null {
            if self.partial_null_set.insert(key) {
                self.partial_null_rows.push(row);
                true
            } else {
                false
            }
        } else if self.complete_set.insert(key) {
            self.complete_rows.push(row);
            true
        } else {
            false
        }
    }

    /// Whether the subquery produced zero rows.
    pub fn is_empty(&self) -> bool {
        self.complete_rows.is_empty() && self.partial_null_rows.is_empty()
    }

    /// Number of columns per tuple.
    pub fn arity(&self) -> usize {
        self.column_types.len()
    }

    /// Known type for column `idx`, if any.
    pub fn column_type(&self, idx: usize) -> Option<DataType> {
        self.column_types.get(idx).copied().flatten()
    }

    /// Clones all distinct constant rows stored in this set (complete rows followed by rows
    /// containing `NULL`).
    #[must_use]
    pub fn raw_rows(&self) -> Vec<Vec<Value>> {
        self.complete_rows
            .iter()
            .chain(self.partial_null_rows.iter())
            .cloned()
            .collect()
    }

    /// Total number of distinct stored tuples (complete + partial-NULL).
    pub fn len(&self) -> usize {
        self.complete_rows.len() + self.partial_null_rows.len()
    }

    /// Evaluates `lhs [NOT] IN self` in UTC.
    pub fn eval(&self, lhs: &[Value], negated: bool) -> Result<Value> {
        self.eval_in_tz(lhs, negated, &TimeZone::Utc)
    }

    /// Evaluates `lhs [NOT] IN self` in `tz` with exact PostgreSQL 3VL NULL semantics.
    pub fn eval_in_tz(&self, lhs: &[Value], negated: bool, tz: &TimeZone) -> Result<Value> {
        if self.is_empty() {
            return Ok(Value::Bool(negated));
        }
        let mut lhs_has_null = false;
        let mut all_lhs_null = true;
        let mut hash_fast_ok = true;
        for (i, lv) in lhs.iter().enumerate() {
            if *lv == Value::Null {
                lhs_has_null = true;
                continue;
            }
            all_lhs_null = false;
            if let (Some(ld), Some(sd)) = (DataType::of_literal(lv), self.column_type(i)) {
                let mixed_compat = DataType::is_mixed_comparable(ld, sd);
                if (ld.kind() != sd.kind() && !mixed_compat)
                    || (ld.enum_type_id() != sd.enum_type_id())
                {
                    return Err(Error::InvalidQuery {
                        kind: QueryErrorKind::UndefinedFunction,
                        message: format!("comparison of {ld:?} with {sd:?}"),
                    });
                }
                if !column_hash_fast_ok(ld, sd, tz) {
                    hash_fast_ok = false;
                }
            } else {
                hash_fast_ok = false;
            }
        }
        if all_lhs_null {
            return Ok(Value::Null);
        }
        if !lhs_has_null {
            let found = if hash_fast_ok {
                let key: Vec<SqlSetKey> = lhs.iter().cloned().map(SqlSetKey).collect();
                self.complete_set.contains(&key)
            } else {
                let mut matched = false;
                for row in &self.complete_rows {
                    if eval_tuple_eq(lhs, row, tz)? == Some(true) {
                        matched = true;
                        break;
                    }
                }
                matched
            };
            if found {
                return Ok(Value::Bool(!negated));
            }
            for row in &self.partial_null_rows {
                if eval_tuple_eq(lhs, row, tz)?.is_none() {
                    return Ok(Value::Null);
                }
            }
            return Ok(Value::Bool(negated));
        }
        for row in self.complete_rows.iter().chain(&self.partial_null_rows) {
            if eval_tuple_eq(lhs, row, tz)?.is_none() {
                return Ok(Value::Null);
            }
        }
        Ok(Value::Bool(negated))
    }
}

fn column_hash_fast_ok(ld: DataType, sd: DataType, tz: &TimeZone) -> bool {
    let dec_float_mix = (ld.is_decimal() && matches!(sd, DataType::Float32 | DataType::Float64))
        || (sd.is_decimal() && matches!(ld, DataType::Float32 | DataType::Float64));
    if dec_float_mix {
        return false;
    }
    if !tz.is_utc() && ld.is_tz_dependent_cmp_with(sd) {
        return false;
    }
    if ld != sd && matches!(ld, DataType::Array(_)) {
        return false;
    }
    true
}
