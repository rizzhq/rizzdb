//! Batch kernels (Phase 6 spec, "Operators"): three-valued filter evaluation with typed
//! comparison kernels, and typed `COUNT`/`SUM` accumulation.

use std::cmp::Ordering;

use nexdb_core::query::{BoundExpr, CmpOp};
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hash, Hasher};

use nexdb_core::{Batch, Column, ColumnId, ColumnVec, Physical, Value};

/// Three-valued truth: `None` is SQL NULL.
pub(crate) type Tri = Option<bool>;

/// Maps a table column to its batch position.
pub(crate) struct Layout<'a>(pub &'a [ColumnId]);

impl Layout<'_> {
    /// The batch position of a needed column.
    pub fn position(&self, c: ColumnId) -> usize {
        self.0.iter().position(|x| *x == c).expect("needed column")
    }

    pub fn column<'b>(&self, batch: &'b Batch, c: ColumnId) -> &'b Column {
        &batch.columns[self.position(c)]
    }
}

/// Compares slot `i` with slot `j` of one column in the total value order (NULL first), equal
/// to `col.get(i).cmp(&col.get(j))` without building values (Phase 12 spec, "Typed
/// comparator").
///
/// Validity first: no code or value of a NULL slot is read (a NULL slot's `Dict` code is
/// unspecified). `Dict` codes below `dict.len()` compare as codes, which relies on the `Dict`
/// invariant that `dict` is sorted and distinct (`Dict::new` debug-asserts it); extras compare
/// by string.
pub(crate) fn cmp_slots(col: &Column, i: usize, j: usize) -> Ordering {
    match (col.validity[i], col.validity[j]) {
        (false, false) => return Ordering::Equal,
        (false, true) => return Ordering::Less,
        (true, false) => return Ordering::Greater,
        (true, true) => {}
    }
    match &col.data {
        ColumnVec::Int64(v) => v[i].cmp(&v[j]),
        ColumnVec::Float64(v) => v[i].cmp(&v[j]),
        ColumnVec::Bool(v) => v[i].cmp(&v[j]),
        ColumnVec::Text(v) => v[i].as_ref().cmp(v[j].as_ref()),
        // `bind` rejects ORDER BY on JSON; compared like `Value` for totality.
        ColumnVec::Json(v) => v[i].cmp(&v[j]),
        ColumnVec::Dict(d) => {
            let (a, b) = (d.codes[i], d.codes[j]);
            let n = d.dict.len();
            if (a as usize) < n && (b as usize) < n {
                a.cmp(&b)
            } else {
                d.string(a).as_ref().cmp(d.string(b).as_ref())
            }
        }
    }
}

/// Typed `column op literal` (no per-row `Value`); `None` for unsupported type pairs.
fn cmp_typed(col: &Column, op: CmpOp, lit: &Value) -> Option<Vec<Tri>> {
    fn map<T>(v: &[T], valid: &[bool], f: impl Fn(&T) -> Ordering, op: CmpOp) -> Vec<Tri> {
        v.iter()
            .zip(valid)
            .map(|(x, ok)| ok.then(|| op.holds(f(x))))
            .collect()
    }
    // An `I64` column (`Int64`, `Decimal`, `Date`, `Timestamp`) compares its integers: the
    // binder checked that the literal's type is comparable with the column's (ADR 0026: a
    // decimal at the column's scale), so physical order is the logical order.
    if let (ColumnVec::Int64(v), Physical::I64(x)) = (&col.data, lit.physical()) {
        return Some(map(v, &col.validity, |a| a.cmp(&x), op));
    }
    Some(match (&col.data, lit) {
        (_, Value::Null) => vec![None; col.len()],
        (ColumnVec::Float64(v), Value::Float64(x)) => map(v, &col.validity, |a| a.cmp(x), op),
        (ColumnVec::Text(v), Value::Text(x)) => {
            map(v, &col.validity, |a| a.as_ref().cmp(x.as_ref()), op)
        }
        (ColumnVec::Dict(d), Value::Text(x)) => {
            // Once per code: the sorted dictionary by two binary searches, `extra` one by one.
            let lo = d.dict.partition_point(|s| s.as_ref() < x.as_ref());
            let hi = d.dict.partition_point(|s| s.as_ref() <= x.as_ref());
            let by_code: Vec<bool> = (0..d.dict.len())
                .map(|k| {
                    op.holds(if k < lo {
                        Ordering::Less
                    } else if k < hi {
                        Ordering::Equal
                    } else {
                        Ordering::Greater
                    })
                })
                .chain(
                    d.extra()
                        .iter()
                        .map(|s| op.holds(s.as_ref().cmp(x.as_ref()))),
                )
                .collect();
            d.codes
                .iter()
                .zip(&col.validity)
                .map(|(c, ok)| ok.then(|| by_code[*c as usize]))
                .collect()
        }
        _ => return None,
    })
}

/// Per-row values of a value expression (column or literal).
fn values(e: &BoundExpr, batch: &Batch, layout: &Layout<'_>) -> Vec<Value> {
    match e {
        BoundExpr::Column(c, _) => {
            let col = layout.column(batch, *c);
            (0..batch.len()).map(|i| col.get(i)).collect()
        }
        BoundExpr::Literal(v) => vec![v.clone(); batch.len()],
        other => eval(other, batch, layout)
            .into_iter()
            .map(|t| t.map_or(Value::Null, Value::Bool))
            .collect(),
    }
}

/// Evaluates a boolean expression over every row of the batch.
pub(crate) fn eval(e: &BoundExpr, batch: &Batch, layout: &Layout<'_>) -> Vec<Tri> {
    let n = batch.len();
    match e {
        BoundExpr::Literal(Value::Bool(b)) => vec![Some(*b); n],
        BoundExpr::Literal(_) => vec![None; n],
        BoundExpr::Column(..) => values(e, batch, layout)
            .into_iter()
            .map(|v| match v {
                Value::Bool(b) => Some(b),
                _ => None,
            })
            .collect(),
        BoundExpr::Cmp(op, a, b) => {
            if let Some((c, op, lit)) = column_literal(*op, a, b)
                && let Some(out) = cmp_typed(layout.column(batch, c), op, lit)
            {
                return out;
            }
            values(a, batch, layout)
                .iter()
                .zip(values(b, batch, layout))
                .map(|(x, y)| x.sql_cmp(&y).map(|o| op.holds(o)))
                .collect()
        }
        BoundExpr::And(a, b) => eval(a, batch, layout)
            .into_iter()
            .zip(eval(b, batch, layout))
            .map(|(x, y)| match (x, y) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            })
            .collect(),
        BoundExpr::Or(a, b) => eval(a, batch, layout)
            .into_iter()
            .zip(eval(b, batch, layout))
            .map(|(x, y)| match (x, y) {
                (Some(true), _) | (_, Some(true)) => Some(true),
                (Some(false), Some(false)) => Some(false),
                _ => None,
            })
            .collect(),
        BoundExpr::Not(a) => eval(a, batch, layout)
            .into_iter()
            .map(|x| x.map(|b| !b))
            .collect(),
        BoundExpr::IsNull(a) => match a.as_ref() {
            BoundExpr::Column(c, _) => layout
                .column(batch, *c)
                .validity
                .iter()
                .map(|ok| Some(!ok))
                .collect(),
            BoundExpr::Literal(v) => vec![Some(*v == Value::Null); n],
            other => eval(other, batch, layout)
                .into_iter()
                .map(|t| Some(t.is_none()))
                .collect(),
        },
    }
}

/// `column op literal` with either operand order (any operator, NULL literals included).
fn column_literal<'a>(
    op: CmpOp,
    a: &'a BoundExpr,
    b: &'a BoundExpr,
) -> Option<(ColumnId, CmpOp, &'a Value)> {
    match (a, b) {
        (BoundExpr::Column(c, _), BoundExpr::Literal(v)) => Some((*c, op, v)),
        (BoundExpr::Literal(v), BoundExpr::Column(c, _)) => Some((*c, op.flipped(), v)),
        _ => None,
    }
}

/// The rows where the filter is `TRUE`, ascending.
pub(crate) fn select(filter: Option<&BoundExpr>, batch: &Batch, layout: &Layout<'_>) -> Vec<usize> {
    match filter {
        None => (0..batch.len()).collect(),
        Some(f) => eval(f, batch, layout)
            .into_iter()
            .enumerate()
            .filter_map(|(i, t)| (t == Some(true)).then_some(i))
            .collect(),
    }
}

/// Per-group typed accumulation of `COUNT`/`SUM` inputs over the selected rows.
#[derive(Clone, Debug, Default)]
pub(crate) struct Sums {
    pub non_null: i64,
    pub int: i128,
    pub float: f64,
}

/// Accumulates `col` into `sums[group[k]]` for every selected row `rows[k]`, in row order.
pub(crate) fn accumulate(col: &Column, rows: &[usize], group: &[u32], sums: &mut [Sums]) {
    match &col.data {
        ColumnVec::Int64(v) => {
            for (&r, &g) in rows.iter().zip(group) {
                if col.validity[r] {
                    sums[g as usize].non_null += 1;
                    sums[g as usize].int += i128::from(v[r]);
                }
            }
        }
        ColumnVec::Float64(v) => {
            for (&r, &g) in rows.iter().zip(group) {
                if col.validity[r] {
                    sums[g as usize].non_null += 1;
                    sums[g as usize].float += v[r].get();
                }
            }
        }
        _ => {
            for (&r, &g) in rows.iter().zip(group) {
                if col.validity[r] {
                    sums[g as usize].non_null += 1;
                }
            }
        }
    }
}

/// A fast non-cryptographic hasher for group keys (FxHash-style multiply-rotate).
#[derive(Default)]
pub(crate) struct FxHasher(u64);

impl Hasher for FxHasher {
    fn finish(&self) -> u64 {
        // The multiply leaves low bits depending on low input bits only; the table picks
        // buckets from low bits, so rotate the well-mixed high bits down (as rustc-hash 2).
        self.0.rotate_left(26)
    }
    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.write_u64(u64::from_le_bytes(word));
        }
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
}

type FxMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;

/// Group keys (one `Vec<Value>` per group, in first-seen order) and the group of each
/// selected row. A single `Dict`, `Int64` or `Text` column groups typed (Phase 7b spec).
pub(crate) fn group(columns: &[&Column], rows: &[usize]) -> (Vec<Vec<Value>>, Vec<u32>) {
    match columns {
        [col] => match &col.data {
            ColumnVec::Dict(d) if d.code_count() <= 2 * rows.len() + 64 => {
                let mut slots = vec![u32::MAX; d.code_count()];
                group_by(
                    col,
                    rows,
                    |r| d.codes[r],
                    |code, next| {
                        let slot = &mut slots[code as usize];
                        if *slot == u32::MAX {
                            *slot = next;
                        }
                        *slot
                    },
                )
            }
            ColumnVec::Dict(d) => group_hashed(col, rows, |r| d.codes[r]),
            ColumnVec::Int64(v) => group_hashed(col, rows, |r| v[r]),
            ColumnVec::Text(v) => group_hashed(col, rows, |r| v[r].as_ref()),
            _ => group_values(columns, rows),
        },
        _ => group_values(columns, rows),
    }
}

fn group_hashed<K: Eq + Hash>(
    col: &Column,
    rows: &[usize],
    key: impl Fn(usize) -> K,
) -> (Vec<Vec<Value>>, Vec<u32>) {
    let mut map: FxMap<K, u32> = FxMap::default();
    group_by(col, rows, key, |k, next| *map.entry(k).or_insert(next))
}

thread_local! {
    /// Phase 25 (item A0; spec "Executor", finding M12): the `Vec<Value>` group keys this
    /// thread's aggregations built (test-only reading, [`group_key_values`]). Today a batch
    /// builds one per local group (one per row for several key columns), and the aggregator
    /// one more per new global group.
    static GROUP_KEY_VALUES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Counts `n` group keys built ([`GROUP_KEY_VALUES`]).
pub(crate) fn count_group_keys(n: usize) {
    GROUP_KEY_VALUES.with(|c| c.set(c.get() + n as u64));
}

/// **Test and measurement only:** the `Vec<Value>` group keys the calling thread's
/// aggregations have built so far (Phase 25 spec, "Executor": `GROUP_KEY_VALUES`).
#[doc(hidden)]
pub fn group_key_values() -> u64 {
    GROUP_KEY_VALUES.with(std::cell::Cell::get)
}

/// Assigns groups for one column: `slot(key, next)` returns the key's group, `next` if new.
/// NULL is one group of its own.
fn group_by<K>(
    col: &Column,
    rows: &[usize],
    key: impl Fn(usize) -> K,
    mut slot: impl FnMut(K, u32) -> u32,
) -> (Vec<Vec<Value>>, Vec<u32>) {
    let mut keys: Vec<Vec<Value>> = Vec::new();
    let mut null = None;
    let mut group_of = Vec::with_capacity(rows.len());
    for &r in rows {
        let next = u32::try_from(keys.len()).expect("groups fit in u32");
        let g = if col.validity[r] {
            slot(key(r), next)
        } else {
            *null.get_or_insert(next)
        };
        if g == next {
            keys.push(vec![col.get(r)]);
        }
        group_of.push(g);
    }
    count_group_keys(keys.len());
    (keys, group_of)
}

/// Any columns: one `Vec<Value>` key per row.
fn group_values(columns: &[&Column], rows: &[usize]) -> (Vec<Vec<Value>>, Vec<u32>) {
    let mut index: FxMap<Vec<Value>, u32> = FxMap::default();
    let mut keys = Vec::new();
    let mut group_of = Vec::with_capacity(rows.len());
    for &r in rows {
        let key: Vec<Value> = columns.iter().map(|c| c.get(r)).collect();
        count_group_keys(1);
        let g = match index.get(&key) {
            Some(g) => *g,
            None => {
                let g = u32::try_from(keys.len()).expect("groups fit in u32");
                index.insert(key.clone(), g);
                keys.push(key);
                g
            }
        };
        group_of.push(g);
    }
    (keys, group_of)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexdb_core::{DataType, Dict};
    use std::sync::Arc;

    fn dict_column(values: &[Option<&str>]) -> Column {
        let dict: Arc<[Arc<str>]> = vec![Arc::from("b"), Arc::from("d")].into();
        let mut col = Column::new(ColumnVec::Dict(Dict::new(dict)), Vec::new());
        for v in values {
            col.push(&v.map_or(Value::Null, Value::text));
        }
        col
    }

    fn text_column(values: &[Option<&str>]) -> Column {
        let mut col = Column::empty(DataType::Text);
        for v in values {
            col.push(&v.map_or(Value::Null, Value::text));
        }
        col
    }

    #[test]
    fn grouping_is_the_same_for_every_representation() {
        let values = [
            Some("d"),
            None,
            Some("a"),
            Some("b"),
            Some("a"),
            None,
            Some("d"),
        ];
        let rows: Vec<usize> = (0..values.len()).collect();
        let expected = (
            vec![
                vec![Value::text("d")],
                vec![Value::Null],
                vec![Value::text("a")],
                vec![Value::text("b")],
            ],
            vec![0, 1, 2, 3, 2, 1, 0],
        );
        let dict = dict_column(&values);
        assert_eq!(group(&[&dict], &rows), expected, "dense");
        assert_eq!(group(&[&dict], &rows[..1]).0, vec![vec![Value::text("d")]]);
        assert_eq!(group(&[&text_column(&values)], &rows), expected, "text");
        let generic = group_values(&[&dict], &rows);
        assert_eq!(generic, expected, "generic");
        // Hashed dictionary path: more codes than selected rows.
        let sparse = group(&[&dict], &[2, 4]);
        assert_eq!(sparse, (vec![vec![Value::text("a")]], vec![0, 0]));
        let mut ints = Column::empty(DataType::Int64);
        for v in [Some(5), None, Some(5), Some(-1)] {
            ints.push(&v.map_or(Value::Null, Value::Int64));
        }
        assert_eq!(
            group(&[&ints], &[0, 1, 2, 3]),
            (
                vec![
                    vec![Value::Int64(5)],
                    vec![Value::Null],
                    vec![Value::Int64(-1)]
                ],
                vec![0, 1, 0, 2]
            )
        );
    }

    /// Typed grouping equals generic grouping on random columns and row subsets of every
    /// size, so both the dense and the hashed dictionary paths run (the boundary included).
    #[test]
    fn typed_grouping_equals_generic_grouping() {
        use rand::{Rng, SeedableRng};
        let mut rng =
            rand_chacha::ChaCha8Rng::seed_from_u64(nexdb_model::seed::env_seed().unwrap_or(7));
        let dict: Arc<[Arc<str>]> = (0..40).map(|i| Arc::from(format!("s{i:02}"))).collect();
        for _ in 0..300 {
            let n = rng.random_range(0..120);
            let text = |rng: &mut rand_chacha::ChaCha8Rng| {
                if rng.random_bool(0.1) {
                    Value::Null
                } else {
                    // Half from the dictionary, half extras.
                    Value::text(&format!("s{:02}", rng.random_range(0..80)))
                }
            };
            let mut d = Column::new(ColumnVec::Dict(Dict::new(dict.clone())), Vec::new());
            let mut t = Column::empty(DataType::Text);
            let mut ints = Column::empty(DataType::Int64);
            for _ in 0..n {
                let v = text(&mut rng);
                d.push(&v);
                t.push(&v);
                ints.push(&if rng.random_bool(0.1) {
                    Value::Null
                } else {
                    // Multiples of 1024: the hasher must not cluster them.
                    Value::Int64(rng.random_range(-5i64..5) << 10)
                });
            }
            let rows: Vec<usize> = (0..n).filter(|_| rng.random_bool(0.7)).collect();
            for col in [&d, &t, &ints] {
                assert_eq!(group(&[col], &rows), group_values(&[col], &rows));
            }
        }
        // Exactly at and just past the dense threshold (code_count <= 2 * rows + 64).
        let one: Arc<[Arc<str>]> = (0..66).map(|i| Arc::from(format!("{i:03}"))).collect();
        let mut d = Column::new(ColumnVec::Dict(Dict::new(one)), Vec::new());
        for i in [0, 5, 0, 65] {
            d.push(&Value::text(&format!("{i:03}")));
        }
        for rows in [&[0usize][..], &[0, 1], &[0, 1, 2, 3]] {
            assert_eq!(group(&[&d], rows), group_values(&[&d], rows));
        }
    }

    #[test]
    fn dictionary_comparisons_match_text_comparisons() {
        let values = [Some("d"), None, Some("a"), Some("b"), Some("e"), Some("c")];
        for lit in ["a", "b", "c", "d", "e", "f", ""] {
            for op in [
                CmpOp::Eq,
                CmpOp::Ne,
                CmpOp::Lt,
                CmpOp::Le,
                CmpOp::Gt,
                CmpOp::Ge,
            ] {
                let lit = Value::text(lit);
                assert_eq!(
                    cmp_typed(&dict_column(&values), op, &lit),
                    cmp_typed(&text_column(&values), op, &lit),
                    "{op:?} {lit:?}"
                );
            }
        }
        let empty = dict_column(&[None, None]);
        assert_eq!(
            cmp_typed(&empty, CmpOp::Eq, &Value::text("x")),
            Some(vec![None, None])
        );
    }

    /// A random orderable column (Phase 12 test U6): kind 0 `Int64`, 1 `Float64` (NaN, ±0.0,
    /// ±inf), 2 `Bool`, 3 `Text`, 4 `Dict` over `b, d, f` (other strings are extras), 5 `Dict`
    /// over an empty dictionary (extras only). NULL slots get garbage payloads, `u32::MAX` codes
    /// for `Dict`.
    fn orderable_column(kind: usize, seeds: &[Option<u8>]) -> Column {
        let mut col = match kind {
            4 => Column::new(
                ColumnVec::Dict(Dict::new(
                    ["b", "d", "f"].into_iter().map(Arc::from).collect(),
                )),
                Vec::new(),
            ),
            5 => Column::new(ColumnVec::Dict(Dict::new(Vec::new().into())), Vec::new()),
            _ => Column::empty(
                [
                    DataType::Int64,
                    DataType::Float64,
                    DataType::Bool,
                    DataType::Text,
                ][kind],
            ),
        };
        for s in seeds {
            let v = s.map_or(Value::Null, |k| match kind {
                0 => Value::Int64([i64::MIN, -1, 0, 1, i64::MAX][usize::from(k % 5)]),
                1 => Value::float(
                    [
                        f64::NAN,
                        -0.0,
                        0.0,
                        f64::INFINITY,
                        f64::NEG_INFINITY,
                        -1.5,
                        2.0,
                    ][usize::from(k % 7)],
                ),
                2 => Value::Bool(k % 2 == 0),
                _ => Value::text(["a", "b", "c", "d", "e", "f", "g", ""][usize::from(k % 8)]),
            });
            col.push(&v);
        }
        for (i, s) in seeds.iter().enumerate() {
            if s.is_none() {
                match &mut col.data {
                    ColumnVec::Int64(v) => v[i] = 42,
                    ColumnVec::Float64(v) => v[i] = nexdb_core::F64::new(f64::NAN),
                    ColumnVec::Bool(v) => v[i] = true,
                    ColumnVec::Text(v) => v[i] = Arc::from("junk"),
                    ColumnVec::Dict(d) => d.codes[i] = u32::MAX,
                    ColumnVec::Json(_) => unreachable!("not orderable"),
                }
            }
        }
        col
    }

    proptest::proptest! {
        #![proptest_config(nexdb_model::seed::proptest_config())]

        /// U6: the typed slot comparator equals `Value::cmp` on every pair of slots.
        #[test]
        fn cmp_slots_equals_value_order(
            kind in 0..6usize,
            seeds in proptest::collection::vec(
                proptest::option::weighted(0.8, proptest::prelude::any::<u8>()),
                0..16,
            ),
        ) {
            let col = orderable_column(kind, &seeds);
            for i in 0..col.len() {
                for j in 0..col.len() {
                    proptest::prop_assert_eq!(
                        cmp_slots(&col, i, j),
                        col.get(i).cmp(&col.get(j)),
                        "slots {} and {}", i, j
                    );
                }
            }
        }
    }
}
