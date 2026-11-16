//! Column batches (ADR 0009), result batches (ADR 0021) and single-column filters (Phase 4
//! spec).

use std::collections::HashMap;
use std::ops::Bound;
use std::sync::Arc;

use crate::error::{Error, Result};
use crate::ids::{ColumnId, RowId};
use crate::schema::DataType;
use crate::value::{F64, Json, Value};

/// Typed column values. NULL slots hold a type default; [`Column::validity`] says which.
#[derive(Clone, Debug)]
pub enum ColumnVec {
    /// `Int64` values.
    Int64(Vec<i64>),
    /// `Float64` values.
    Float64(Vec<F64>),
    /// `Bool` values.
    Bool(Vec<bool>),
    /// `Text` values.
    Text(Vec<Arc<str>>),
    /// `Json` values.
    Json(Vec<Json>),
    /// `Text` values as dictionary codes (Phase 7b spec, "ADR 0009 extension").
    Dict(Dict),
}

/// Dictionary-encoded text: codes below `dict.len()` index `dict`, the others index `extra`.
///
/// Invariant: equal codes if and only if equal strings (`extra` holds no string of `dict` and
/// no duplicates). Codes into `dict` keep string order when `dict` is sorted.
#[derive(Clone, Debug)]
pub struct Dict {
    /// Shared dictionary (a segment's, sorted and distinct).
    pub dict: Arc<[Arc<str>]>,
    /// Strings not in `dict`, distinct, in first-use order (private, so it stays in step
    /// with `extra_codes`).
    extra: Vec<Arc<str>>,
    /// One code per slot; a NULL slot's code is unspecified (check validity first).
    pub codes: Vec<u32>,
    /// Code of each `extra` string.
    extra_codes: HashMap<Arc<str>, u32>,
}

impl Dict {
    /// An empty column over a shared dictionary (sorted and distinct).
    pub fn new(dict: Arc<[Arc<str>]>) -> Self {
        debug_assert!(dict.windows(2).all(|w| w[0] < w[1]), "sorted, distinct");
        Self {
            dict,
            extra: Vec::new(),
            codes: Vec::new(),
            extra_codes: HashMap::new(),
        }
    }

    /// Strings added beyond `dict`; their codes start at `dict.len()`.
    pub fn extra(&self) -> &[Arc<str>] {
        &self.extra
    }

    /// Number of distinct codes (`dict` and `extra`).
    pub fn code_count(&self) -> usize {
        self.dict.len() + self.extra.len()
    }

    /// The string of a code.
    pub fn string(&self, code: u32) -> &Arc<str> {
        let code = code as usize;
        match code.checked_sub(self.dict.len()) {
            None => &self.dict[code],
            Some(e) => &self.extra[e],
        }
    }

    /// The code of a string, adding it to `extra` if it is new. `dict` must be sorted.
    ///
    /// # Panics
    ///
    /// Panics if the code space (`u32`) is exhausted.
    pub fn code_of(&mut self, s: &Arc<str>) -> u32 {
        if let Ok(c) = self.dict.binary_search(s) {
            return u32::try_from(c).expect("dictionary codes fit in u32");
        }
        if let Some(c) = self.extra_codes.get(s) {
            return *c;
        }
        let code =
            u32::try_from(self.dict.len() + self.extra.len()).expect("dictionary codes fit in u32");
        self.extra.push(s.clone());
        self.extra_codes.insert(s.clone(), code);
        code
    }
}

/// One column of a batch. Equality is logical: same type, length, validity and values in
/// valid slots (a [`ColumnVec::Dict`] column equals a [`ColumnVec::Text`] column with the same
/// strings).
#[derive(Clone, Debug)]
pub struct Column {
    /// Values.
    pub data: ColumnVec,
    /// `validity[i]` is false for NULL.
    pub validity: Vec<bool>,
}

impl Column {
    /// An empty column of a type.
    pub fn empty(data_type: DataType) -> Self {
        let data = match data_type {
            DataType::Int64 => ColumnVec::Int64(Vec::new()),
            DataType::Float64 => ColumnVec::Float64(Vec::new()),
            DataType::Bool => ColumnVec::Bool(Vec::new()),
            DataType::Text => ColumnVec::Text(Vec::new()),
            DataType::Json => ColumnVec::Json(Vec::new()),
            DataType::Decimal { .. } | DataType::Date | DataType::Timestamp => unreachable!(
                "phase-22/5: Decimal, Date and Timestamp columns are refused by the schema gate"
            ),
        };
        Self {
            data,
            validity: Vec::new(),
        }
    }

    /// An empty column of a type with room for `n` values.
    pub fn with_capacity(data_type: DataType, n: usize) -> Self {
        let data = match data_type {
            DataType::Int64 => ColumnVec::Int64(Vec::with_capacity(n)),
            DataType::Float64 => ColumnVec::Float64(Vec::with_capacity(n)),
            DataType::Bool => ColumnVec::Bool(Vec::with_capacity(n)),
            DataType::Text => ColumnVec::Text(Vec::with_capacity(n)),
            DataType::Json => ColumnVec::Json(Vec::with_capacity(n)),
            DataType::Decimal { .. } | DataType::Date | DataType::Timestamp => unreachable!(
                "phase-22/5: Decimal, Date and Timestamp columns are refused by the schema gate"
            ),
        };
        Self {
            data,
            validity: Vec::with_capacity(n),
        }
    }

    /// Number of values.
    pub fn len(&self) -> usize {
        self.validity.len()
    }

    /// Whether the column is empty.
    pub fn is_empty(&self) -> bool {
        self.validity.is_empty()
    }

    /// Appends a value of the column's type, or NULL.
    ///
    /// # Panics
    ///
    /// Panics if the value has a different type.
    pub fn push(&mut self, value: &Value) {
        self.validity.push(*value != Value::Null);
        match (&mut self.data, value) {
            (ColumnVec::Int64(v), Value::Int64(x)) => v.push(*x),
            (ColumnVec::Int64(v), Value::Null) => v.push(0),
            (ColumnVec::Float64(v), Value::Float64(x)) => v.push(*x),
            (ColumnVec::Float64(v), Value::Null) => v.push(F64::new(0.0)),
            (ColumnVec::Bool(v), Value::Bool(x)) => v.push(*x),
            (ColumnVec::Bool(v), Value::Null) => v.push(false),
            (ColumnVec::Text(v), Value::Text(x)) => v.push(x.clone()),
            (ColumnVec::Text(v), Value::Null) => v.push(Arc::from("")),
            (ColumnVec::Dict(d), Value::Text(x)) => {
                let code = d.code_of(x);
                d.codes.push(code);
            }
            (ColumnVec::Dict(d), Value::Null) => d.codes.push(0),
            (ColumnVec::Json(v), Value::Json(x)) => v.push(x.clone()),
            (ColumnVec::Json(v), Value::Null) => v.push(Json::parse("null").expect("valid JSON")),
            (data, value) => panic!("{value:?} does not fit column {data:?}"),
        }
    }

    /// The value at `i`.
    pub fn get(&self, i: usize) -> Value {
        if !self.validity[i] {
            return Value::Null;
        }
        match &self.data {
            ColumnVec::Int64(v) => Value::Int64(v[i]),
            ColumnVec::Float64(v) => Value::Float64(v[i]),
            ColumnVec::Bool(v) => Value::Bool(v[i]),
            ColumnVec::Text(v) => Value::Text(v[i].clone()),
            ColumnVec::Json(v) => Value::Json(v[i].clone()),
            ColumnVec::Dict(d) => Value::Text(d.string(d.codes[i]).clone()),
        }
    }

    /// Appends slot `i` of `src` (same type), copying typed data without building a `Value`
    /// where the variants match (for `Dict`, when both share the same `dict`).
    ///
    /// # Panics
    ///
    /// Panics if the types differ.
    pub fn push_from(&mut self, src: &Column, i: usize) {
        let ok = src.validity[i];
        match (&mut self.data, &src.data) {
            (ColumnVec::Int64(v), ColumnVec::Int64(s)) => v.push(s[i]),
            (ColumnVec::Float64(v), ColumnVec::Float64(s)) => v.push(s[i]),
            (ColumnVec::Bool(v), ColumnVec::Bool(s)) => v.push(s[i]),
            (ColumnVec::Text(v), ColumnVec::Text(s)) => v.push(s[i].clone()),
            (ColumnVec::Dict(d), ColumnVec::Dict(s))
                if Arc::ptr_eq(&d.dict, &s.dict) && s.codes[i] < d.dict.len() as u32 =>
            {
                d.codes.push(s.codes[i]);
            }
            _ => {
                self.push(&src.get(i));
                return;
            }
        }
        self.validity.push(ok);
    }
}

impl Column {
    /// The column's logical type ([`ColumnVec::Dict`] is [`DataType::Text`]).
    pub fn data_type(&self) -> DataType {
        match &self.data {
            ColumnVec::Int64(_) => DataType::Int64,
            ColumnVec::Float64(_) => DataType::Float64,
            ColumnVec::Bool(_) => DataType::Bool,
            ColumnVec::Text(_) | ColumnVec::Dict(_) => DataType::Text,
            ColumnVec::Json(_) => DataType::Json,
        }
    }

    /// A new column with the values at `rows`, in that order (repeats allowed). Typed copy:
    /// `Int64`/`Float64`/`Bool` copy values, `Text`/`Json` clone `Arc`s, `Dict` gathers codes
    /// and shares `dict` (the `Arc`), with `extra`/`extra_codes` cloned. Logically equal to
    /// pushing `self.get(r)` for each `r`. Known cost: O(distinct extras) per gather of a
    /// `Dict` column (the extras are cloned whole, also when `rows` uses none of them); extras
    /// are rare (text outside the segment dictionary: delta and own-write rows).
    ///
    /// # Panics
    ///
    /// Panics if an index is out of bounds.
    pub fn gather(&self, rows: &[usize]) -> Column {
        fn pick<T: Clone>(v: &[T], rows: &[usize]) -> Vec<T> {
            rows.iter().map(|&r| v[r].clone()).collect()
        }
        let data = match &self.data {
            ColumnVec::Int64(v) => ColumnVec::Int64(pick(v, rows)),
            ColumnVec::Float64(v) => ColumnVec::Float64(pick(v, rows)),
            ColumnVec::Bool(v) => ColumnVec::Bool(pick(v, rows)),
            ColumnVec::Text(v) => ColumnVec::Text(pick(v, rows)),
            ColumnVec::Json(v) => ColumnVec::Json(pick(v, rows)),
            // A NULL slot's code is copied as is (unspecified either way).
            ColumnVec::Dict(d) => ColumnVec::Dict(Dict {
                dict: d.dict.clone(),
                extra: d.extra.clone(),
                codes: pick(&d.codes, rows),
                extra_codes: d.extra_codes.clone(),
            }),
        };
        Column {
            data,
            validity: pick(&self.validity, rows),
        }
    }
}

impl PartialEq for Column {
    fn eq(&self, other: &Self) -> bool {
        // NULL slots may hold any value; compare the valid ones.
        fn valid_eq<T: PartialEq>(a: &[T], b: &[T], valid: &[bool]) -> bool {
            valid.iter().enumerate().all(|(i, ok)| !ok || a[i] == b[i])
        }
        if self.validity != other.validity {
            return false;
        }
        let v = &self.validity;
        match (&self.data, &other.data) {
            (ColumnVec::Int64(a), ColumnVec::Int64(b)) => valid_eq(a, b, v),
            (ColumnVec::Float64(a), ColumnVec::Float64(b)) => valid_eq(a, b, v),
            (ColumnVec::Bool(a), ColumnVec::Bool(b)) => valid_eq(a, b, v),
            (ColumnVec::Text(a), ColumnVec::Text(b)) => valid_eq(a, b, v),
            (ColumnVec::Json(a), ColumnVec::Json(b)) => valid_eq(a, b, v),
            (ColumnVec::Dict(_) | ColumnVec::Text(_), ColumnVec::Dict(_) | ColumnVec::Text(_)) => {
                (0..self.len()).all(|i| self.get(i) == other.get(i))
            }
            _ => false,
        }
    }
}

impl Eq for Column {}

/// Rows in `RowId` order, stored by column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Batch {
    /// Row identities, one per row.
    pub row_ids: Vec<RowId>,
    /// Columns, each with one value per row.
    pub columns: Vec<Column>,
}

impl Batch {
    /// Builds a batch from rows (values in column order).
    pub fn from_rows(types: &[DataType], rows: Vec<(RowId, Vec<Value>)>) -> Self {
        let mut columns: Vec<Column> = types.iter().map(|t| Column::empty(*t)).collect();
        let mut row_ids = Vec::with_capacity(rows.len());
        for (id, values) in rows {
            row_ids.push(id);
            for (c, v) in columns.iter_mut().zip(&values) {
                c.push(v);
            }
        }
        Self { row_ids, columns }
    }

    /// The rows (values in column order).
    pub fn rows(&self) -> Vec<(RowId, Vec<Value>)> {
        (0..self.row_ids.len())
            .map(|i| {
                (
                    self.row_ids[i],
                    self.columns.iter().map(|c| c.get(i)).collect(),
                )
            })
            .collect()
    }

    /// Number of rows.
    pub fn len(&self) -> usize {
        self.row_ids.len()
    }

    /// Whether the batch has no rows.
    pub fn is_empty(&self) -> bool {
        self.row_ids.is_empty()
    }
}

/// Rows of a query result, stored by column (ADR 0021). Unlike [`Batch`], it has no `row_ids`:
/// projections and aggregates have no row identity.
///
/// Invariant (checked by [`ResultBatch::new`]): at least one column; all columns have the same
/// length.
#[derive(Clone, Debug)]
pub struct ResultBatch {
    columns: Vec<Column>,
}

impl ResultBatch {
    /// A batch of equally long columns.
    ///
    /// # Panics
    ///
    /// Panics if `columns` is empty or the lengths differ.
    pub fn new(columns: Vec<Column>) -> Self {
        assert!(
            !columns.is_empty(),
            "a result batch has at least one column"
        );
        let n = columns[0].len();
        assert!(
            columns.iter().all(|c| c.len() == n),
            "result batch columns differ in length"
        );
        Self { columns }
    }

    /// Number of rows.
    pub fn len(&self) -> usize {
        self.columns[0].len()
    }

    /// Whether the batch has no rows.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The columns, in output order.
    pub fn columns(&self) -> &[Column] {
        &self.columns
    }

    /// Column `i`.
    ///
    /// # Panics
    ///
    /// Panics if `i` is out of bounds.
    pub fn column(&self, i: usize) -> &Column {
        &self.columns[i]
    }

    /// The columns, by value.
    pub fn into_columns(self) -> Vec<Column> {
        self.columns
    }
}

/// A filter on one column: non-NULL values of the column's type inside the bounds (SQL
/// three-valued logic: NULL never matches).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValueRange {
    /// Filtered column (of the table).
    pub column: ColumnId,
    /// Lower bound.
    pub lower: Bound<Value>,
    /// Upper bound.
    pub upper: Bound<Value>,
}

impl ValueRange {
    /// Checks that each bounded side has the column's type.
    pub fn validate(&self, data_type: DataType) -> Result<()> {
        for bound in [&self.lower, &self.upper] {
            if let Bound::Included(v) | Bound::Excluded(v) = bound
                && !data_type.admits(v)
            {
                return Err(Error::TypeMismatch {
                    column: self.column,
                });
            }
        }
        Ok(())
    }

    /// Whether a value matches.
    pub fn matches(&self, value: &Value) -> bool {
        if *value == Value::Null {
            return false;
        }
        let above = match &self.lower {
            Bound::Unbounded => true,
            Bound::Included(l) => value >= l,
            Bound::Excluded(l) => value > l,
        };
        let below = match &self.upper {
            Bound::Unbounded => true,
            Bound::Included(u) => value <= u,
            Bound::Excluded(u) => value < u,
        };
        above && below
    }

    /// Whether some non-NULL value in `[min, max]` could match (zone-map test; false positives
    /// allowed, false negatives never).
    pub fn may_match(&self, min: &Value, max: &Value) -> bool {
        let above = match &self.upper {
            Bound::Unbounded => true,
            Bound::Included(u) => min <= u,
            Bound::Excluded(u) => min < u,
        };
        let below = match &self.lower {
            Bound::Unbounded => true,
            Bound::Included(l) => max >= l,
            Bound::Excluded(l) => max > l,
        };
        above && below
    }
}

/// Random columns of every variant for the result tests (Phase 12 test plan U1, U3, U4).
#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use proptest::prelude::*;

    /// Column kinds: the five types, then `Text` stored as `Dict` (kind 5).
    pub const KINDS: usize = 6;

    /// The logical type of a kind.
    pub fn data_type(kind: usize) -> DataType {
        [
            DataType::Int64,
            DataType::Float64,
            DataType::Bool,
            DataType::Text,
            DataType::Json,
            DataType::Text,
        ][kind]
    }

    /// The value of a kind for a small seed, so values repeat (extremes, NaN, ±0.0, ±inf).
    pub fn value(kind: usize, k: u8) -> Value {
        match kind {
            0 => match k {
                0 => Value::Int64(i64::MIN),
                255 => Value::Int64(i64::MAX),
                _ => Value::Int64(i64::from(k % 16) - 8),
            },
            1 => Value::float(
                [
                    f64::NAN,
                    -0.0,
                    0.0,
                    f64::INFINITY,
                    f64::NEG_INFINITY,
                    1.5,
                    -2.25,
                    1e300,
                ][usize::from(k % 8)],
            ),
            2 => Value::Bool(k % 2 == 1),
            3 | 5 => Value::text(&format!("s{}", k % 10)),
            _ => Value::Json(Json::parse(&format!("[{}]", k % 5)).expect("valid JSON")),
        }
    }

    /// The sorted dictionary of `Dict` columns: `s0, s2, s4, s6` (other strings are extras).
    pub fn dict() -> Arc<[Arc<str>]> {
        ["s0", "s2", "s4", "s6"]
            .into_iter()
            .map(Arc::from)
            .collect()
    }

    /// A column of a kind: `None` is NULL, `Some(k)` is `value(kind, k)`. NULL slots hold the
    /// payload `junk` (a code near `u32::MAX` for `Dict`, out of range), which every reader
    /// must ignore.
    pub fn column(kind: usize, seeds: &[Option<u8>], junk: u8) -> Column {
        let mut col = if kind == 5 {
            Column {
                data: ColumnVec::Dict(Dict::new(dict())),
                validity: Vec::new(),
            }
        } else {
            Column::empty(data_type(kind))
        };
        for s in seeds {
            col.push(&s.map_or(Value::Null, |k| value(kind, k)));
        }
        for (i, _) in seeds.iter().enumerate().filter(|(_, s)| s.is_none()) {
            match &mut col.data {
                ColumnVec::Int64(v) => v[i] = i64::from(junk),
                ColumnVec::Float64(v) => v[i] = F64::new(f64::from(junk)),
                ColumnVec::Bool(v) => v[i] = junk % 2 == 1,
                ColumnVec::Text(v) => v[i] = Arc::from(format!("junk{junk}")),
                ColumnVec::Json(v) => v[i] = Json::parse(&junk.to_string()).expect("valid"),
                ColumnVec::Dict(d) => d.codes[i] = u32::MAX - u32::from(junk),
            }
        }
        col
    }

    /// Seeds for up to 24 slots, about one in five NULL.
    pub fn seeds() -> impl Strategy<Value = Vec<Option<u8>>> {
        prop::collection::vec(prop::option::weighted(0.8, any::<u8>()), 0..24)
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{KINDS, column, data_type, seeds};
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(nexdb_model::seed::proptest_config())]

        /// U1: a gather equals pushing the values (repeats and empty selections included);
        /// a `Dict` gather shares the dictionary.
        #[test]
        fn gather_equals_pushing_values(
            kind in 0..KINDS,
            seeds in seeds(),
            junk in any::<u8>(),
            picks in prop::collection::vec(any::<prop::sample::Index>(), 0..40),
        ) {
            let col = column(kind, &seeds, junk);
            let rows: Vec<usize> = if seeds.is_empty() {
                Vec::new()
            } else {
                picks.iter().map(|i| i.index(seeds.len())).collect()
            };
            let gathered = col.gather(&rows);
            let mut expected = Column::empty(data_type(kind));
            for &r in &rows {
                expected.push(&col.get(r));
            }
            prop_assert_eq!(gathered.len(), rows.len());
            prop_assert_eq!(gathered.data_type(), data_type(kind));
            prop_assert_eq!(&gathered, &expected);
            match (&gathered.data, &col.data) {
                (ColumnVec::Dict(g), ColumnVec::Dict(c)) => {
                    prop_assert!(Arc::ptr_eq(&g.dict, &c.dict));
                    prop_assert_eq!(g.extra(), c.extra());
                    // `extra_codes` came along: a known extra keeps its code.
                    let mut g = g.clone();
                    for s in c.extra() {
                        let code = c.extra_codes[s];
                        prop_assert_eq!(g.code_of(s), code);
                    }
                }
                (ColumnVec::Dict(_), _) | (_, ColumnVec::Dict(_)) => prop_assert!(false, "variant"),
                _ => {}
            }
        }
    }

    /// U2: the logical type of every variant.
    #[test]
    fn column_data_types() {
        for kind in 0..KINDS {
            assert_eq!(
                column(kind, &[Some(1), None], 3).data_type(),
                data_type(kind)
            );
        }
        assert_eq!(
            column(5, &[], 0).data_type(),
            DataType::Text,
            "Dict is Text"
        );
    }

    #[test]
    #[should_panic(expected = "at least one column")]
    fn result_batch_needs_a_column() {
        let _ = ResultBatch::new(Vec::new());
    }

    #[test]
    #[should_panic(expected = "differ in length")]
    fn result_batch_columns_have_equal_lengths() {
        let _ = ResultBatch::new(vec![column(0, &[Some(1)], 0), column(3, &[], 0)]);
    }

    #[test]
    fn batch_round_trips_rows_with_nulls() {
        let rows = vec![
            (RowId::new(1), vec![Value::text("a"), Value::float(1.5)]),
            (RowId::new(4), vec![Value::Null, Value::Null]),
        ];
        let b = Batch::from_rows(&[DataType::Text, DataType::Float64], rows.clone());
        assert_eq!(b.len(), 2);
        assert_eq!(b.rows(), rows);
    }

    #[test]
    fn dictionary_columns_push_get_and_compare_logically() {
        let dict: Arc<[Arc<str>]> = vec![Arc::from("a"), Arc::from("c")].into();
        let values = ["c", "", "b", "a", "b", "z"];
        let mut d = Column {
            data: ColumnVec::Dict(Dict::new(dict.clone())),
            validity: Vec::new(),
        };
        let mut t = Column::empty(DataType::Text);
        for v in values {
            let v = if v.is_empty() {
                Value::Null
            } else {
                Value::text(v)
            };
            d.push(&v);
            t.push(&v);
        }
        let ColumnVec::Dict(inner) = &d.data else {
            unreachable!()
        };
        assert_eq!(inner.codes[0], 1);
        assert_eq!(inner.codes[3], 0);
        assert_eq!(inner.codes[2], inner.codes[4], "equal strings, equal codes");
        assert_eq!(inner.extra().len(), 2, "b and z once each");
        assert_eq!(d, t, "logical equality across representations");
        // Copies: codes into the shared dictionary stay codes; extras go through values.
        let mut copy = Column {
            data: ColumnVec::Dict(Dict::new(dict)),
            validity: Vec::new(),
        };
        for i in [5, 0, 1, 2] {
            copy.push_from(&d, i);
        }
        let expected: Vec<Value> = [5, 0, 1, 2].iter().map(|i| t.get(*i)).collect();
        assert_eq!((0..4).map(|i| copy.get(i)).collect::<Vec<_>>(), expected);
        let mut other = Column::empty(DataType::Text);
        other.push_from(&d, 2);
        assert_eq!(other.get(0), Value::text("b"));
        // NULL slots may hold anything.
        let mut a = Column::empty(DataType::Int64);
        a.push(&Value::Null);
        let b = Column {
            data: ColumnVec::Int64(vec![7]),
            validity: vec![false],
        };
        assert_eq!(a, b);
        assert_ne!(
            Column::empty(DataType::Int64),
            Column::empty(DataType::Text),
            "types differ"
        );
    }

    #[test]
    fn value_range_semantics() {
        let r = ValueRange {
            column: ColumnId::new(2),
            lower: Bound::Excluded(Value::float(1.0)),
            upper: Bound::Unbounded,
        };
        assert!(!r.matches(&Value::Null));
        assert!(!r.matches(&Value::float(1.0)));
        assert!(r.matches(&Value::float(f64::NAN)), "NaN sorts above +inf");
        assert!(r.may_match(&Value::float(0.0), &Value::float(2.0)));
        assert!(!r.may_match(&Value::float(-5.0), &Value::float(1.0)));
        assert_eq!(
            r.validate(DataType::Int64),
            Err(Error::TypeMismatch {
                column: ColumnId::new(2)
            })
        );
    }
}
