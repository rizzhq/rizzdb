//! Batch kernels: three-valued filter evaluation with typed
//! comparison kernels, and typed `COUNT`/`SUM` accumulation.

use std::cmp::Ordering;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use rizzdb_core::ast::InList;
use rizzdb_core::ast::{BoundExpr, CmpOp, Order};
use rizzdb_core::{
    Batch, Column, ColumnId, ColumnVec, DataType, F64, Physical, PhysicalType, ResultBatch, Value,
};

/// Three-valued truth: `None` is SQL NULL.
pub type Tri = Option<bool>;

/// Maps a table column to its batch position.
pub struct Layout<'a>(pub &'a [ColumnId]);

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
/// to `col.get(i).cmp(&col.get(j))` without building values.
///
/// Validity first: no code or value of a NULL slot is read (a NULL slot's `Dict` code is
/// unspecified). `Dict` codes below `dict.len()` compare as codes, which relies on the `Dict`
/// invariant that `dict` is sorted and distinct (`Dict::new` debug-asserts it); extras compare
/// by string.
pub fn cmp_slots(col: &Column, i: usize, j: usize) -> Ordering {
    match (col.validity()[i], col.validity()[j]) {
        (false, false) => return Ordering::Equal,
        (false, true) => return Ordering::Less,
        (true, false) => return Ordering::Greater,
        (true, true) => {}
    }
    match col.data() {
        ColumnVec::Int16(v) => v[i].cmp(&v[j]),
        ColumnVec::Int32(v) => v[i].cmp(&v[j]),
        ColumnVec::Int64(v) => v[i].cmp(&v[j]),
        ColumnVec::Int128(v) => v[i].cmp(&v[j]),
        ColumnVec::Float32(v) => v[i].cmp(&v[j]),
        ColumnVec::Float64(v) => v[i].cmp(&v[j]),
        ColumnVec::Bool(v) => v[i].cmp(&v[j]),
        ColumnVec::Text(v) => v[i].as_ref().cmp(v[j].as_ref()),
        // `bind` rejects ORDER BY on JSON/Bytes; compared like `Value` for totality.
        ColumnVec::Json(v) => v[i].cmp(&v[j]),
        ColumnVec::Bytes(v) => v[i].as_ref().cmp(v[j].as_ref()),
        ColumnVec::Array(v) => v[i].cmp(&v[j]),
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

/// Compares slots `i` and `j` of `col` under [`rizzdb_core::ast::Order`] (`ASC`/`DESC` and
/// `NULLS FIRST`/`NULLS LAST`).
#[inline]
pub fn cmp_slots_order(
    col: &Column,
    i: usize,
    j: usize,
    order: rizzdb_core::ast::Order,
) -> Ordering {
    match (col.validity()[i], col.validity()[j]) {
        (false, false) => Ordering::Equal,
        (false, true) => {
            if order.nulls_first() {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (true, false) => {
            if order.nulls_first() {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (true, true) => {
            let o = cmp_slots(col, i, j);
            if order.is_desc() { o.reverse() } else { o }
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
    // An integer or decimal/temporal column compares its physical integers: the binder checked
    // that the literal's type is comparable with the column's (ADR-0026: a decimal at the
    // column's scale), so physical order is the logical order.
    if DataType::of_literal(lit).is_some_and(|lt| DataType::comparable(col.data_type(), lt)) {
        match (col.data(), lit.physical_for(col.data_type())) {
            (ColumnVec::Int16(v), Physical::I16(x)) => {
                return Some(map(v, col.validity(), |a| a.cmp(&x), op));
            }
            (ColumnVec::Int32(v), Physical::I32(x)) => {
                return Some(map(v, col.validity(), |a| a.cmp(&x), op));
            }
            (ColumnVec::Int64(v), Physical::I64(x)) => {
                return Some(map(v, col.validity(), |a| a.cmp(&x), op));
            }
            (ColumnVec::Int128(v), Physical::I128(x)) => {
                return Some(map(v, col.validity(), |a| a.cmp(&x), op));
            }
            _ => {}
        }
    }
    Some(match (col.data(), lit) {
        (_, Value::Null) => vec![None; col.len()],
        (ColumnVec::Float32(v), Value::Float32(x)) => map(v, col.validity(), |a| a.cmp(x), op),
        (ColumnVec::Float64(v), Value::Float64(x)) => map(v, col.validity(), |a| a.cmp(x), op),
        (ColumnVec::Text(v), Value::Text(x)) => {
            map(v, col.validity(), |a| a.as_ref().cmp(x.as_ref()), op)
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
                .zip(col.validity())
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
pub fn eval(e: &BoundExpr, batch: &Batch, layout: &Layout<'_>) -> Vec<Tri> {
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
        BoundExpr::InList(list) => in_list(list, layout.column(batch, list.column())),
        BoundExpr::IsNull(a) => match a.as_ref() {
            BoundExpr::Column(c, _) => layout
                .column(batch, *c)
                .validity()
                .iter()
                .map(|ok| Some(!ok))
                .collect(),
            BoundExpr::Literal(v) => vec![Some(*v == Value::Null); n],
            other => eval(other, batch, layout)
                .into_iter()
                .map(|t| Some(t.is_none()))
                .collect(),
        },
        BoundExpr::Like {
            expr,
            pattern,
            negated,
        } => {
            // A column against a literal pattern: compiled once, the strings tested in place
            // (a dictionary's once per entry).
            if let (BoundExpr::Column(c, _), BoundExpr::Literal(Value::Text(p))) =
                (expr.as_ref(), pattern.as_ref())
                && let Some(out) = like_typed(layout.column(batch, *c), p, *negated)
            {
                return out;
            }
            let mut out = Vec::with_capacity(n);
            for i in 0..n {
                let v = match expr.as_ref() {
                    BoundExpr::Column(c, _) => layout.column(batch, *c).get(i),
                    BoundExpr::Literal(v) => v.clone(),
                    _ => Value::Null,
                };
                let p = match pattern.as_ref() {
                    BoundExpr::Column(c, _) => layout.column(batch, *c).get(i),
                    BoundExpr::Literal(v) => v.clone(),
                    _ => Value::Null,
                };
                out.push(match rizzdb_core::ast::eval_like(&v, &p, *negated) {
                    Value::Bool(b) => Some(b),
                    _ => None,
                });
            }
            out
        }
    }
}

/// `col IN (list)` per row: an integer column probes the list's set, a float or text column
/// searches the sorted values, a dictionary column tests each entry the batch uses once.
fn in_list(list: &InList, col: &Column) -> Vec<Tri> {
    let valid = col.validity();
    let text = |s: &str| {
        list.values()
            .binary_search_by(|v| match v {
                Value::Text(t) => t.as_ref().cmp(s),
                // A list of a text column holds texts (`simplify_expr`); another value
                // sorts by `Value`'s order of types, which is not looked at here.
                _ => Ordering::Less,
            })
            .is_ok()
    };
    match (col.data(), list.ints()) {
        (ColumnVec::Int16(v), Some(set)) => v
            .iter()
            .zip(valid)
            .map(|(x, ok)| {
                if *ok {
                    list.answer(set.contains(i64::from(*x)))
                } else {
                    None
                }
            })
            .collect(),
        (ColumnVec::Int32(v), Some(set)) => v
            .iter()
            .zip(valid)
            .map(|(x, ok)| {
                if *ok {
                    list.answer(set.contains(i64::from(*x)))
                } else {
                    None
                }
            })
            .collect(),
        (ColumnVec::Int64(v), Some(set)) => v
            .iter()
            .zip(valid)
            .map(|(x, ok)| {
                if *ok {
                    list.answer(set.contains(*x))
                } else {
                    None
                }
            })
            .collect(),
        (ColumnVec::Text(v), None) if list.data_type() == DataType::Text => v
            .iter()
            .zip(valid)
            .map(|(s, ok)| if *ok { list.answer(text(s)) } else { None })
            .collect(),
        (ColumnVec::Dict(d), None) if list.data_type() == DataType::Text => {
            // 0 not yet, else 1 + whether the entry is in the list.
            let mut by_code = vec![0u8; d.dict.len() + d.extra().len()];
            d.codes
                .iter()
                .zip(valid)
                .map(|(code, ok)| {
                    if !*ok {
                        return None;
                    }
                    let known = &mut by_code[*code as usize];
                    if *known == 0 {
                        *known = 1 + u8::from(text(d.string(*code)));
                    }
                    list.answer(*known == 2)
                })
                .collect()
        }
        _ => (0..col.len())
            .map(|i| match list.eval(&col.get(i)) {
                Value::Bool(b) => Some(b),
                _ => None,
            })
            .collect(),
    }
}

/// `col [NOT] LIKE pattern` for a `Text` or `Dict` column (`None` for another column, which
/// the row-by-row evaluation answers): NULL for a NULL slot.
fn like_typed(col: &Column, pattern: &str, negated: bool) -> Option<Vec<Tri>> {
    let pattern = rizzdb_core::ast::LikePattern::new(pattern);
    let valid = col.validity();
    match col.data() {
        ColumnVec::Text(v) => Some(
            v.iter()
                .zip(valid)
                .map(|(s, ok)| ok.then(|| pattern.matches(s) != negated))
                .collect(),
        ),
        ColumnVec::Dict(d) => {
            // Each entry the batch uses is tested once: 0 not yet, else 1 + the answer.
            let mut by_code = vec![0u8; d.dict.len() + d.extra().len()];
            Some(
                d.codes
                    .iter()
                    .zip(valid)
                    .map(|(code, ok)| {
                        ok.then(|| {
                            let known = &mut by_code[*code as usize];
                            if *known == 0 {
                                *known = 1 + u8::from(pattern.matches(d.string(*code)) != negated);
                            }
                            *known == 2
                        })
                    })
                    .collect(),
            )
        }
        _ => None,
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
pub fn select(
    filter: Option<&BoundExpr>,
    batch: &Batch,
    layout: &Layout<'_>,
) -> rizzdb_core::Result<Vec<usize>> {
    let out = match filter {
        None => (0..batch.len()).collect(),
        Some(f) => eval(f, batch, layout)
            .into_iter()
            .enumerate()
            .filter_map(|(i, t)| (t == Some(true)).then_some(i))
            .collect(),
    };
    Ok(out)
}

/// Per-group typed accumulation of `COUNT`/`SUM` inputs over the selected rows.
///
/// Uses an exact 192-bit signed two's-complement accumulator `(int_lo, int_hi)` (`hi * 2^128 + lo`)
/// so `SUM` overflow depends only on the final total (order-independent across row permutations)
/// and `AVG` over `DECIMAL(38, s)` keeps single rounding without catastrophic cancellation.
#[derive(Clone, Debug, Default)]
pub struct Sums {
    pub non_null: i64,
    pub int_lo: u128,
    pub int_hi: i64,
    pub float: f64,
    pub float32: f32,
}

impl Sums {
    #[inline]
    pub fn add_i128_only(&mut self, x: i128) {
        let (new_lo, carry) = self.int_lo.overflowing_add(x.cast_unsigned());
        let x_hi = if x < 0 { -1i64 } else { 0i64 };
        self.int_lo = new_lo;
        self.int_hi = self
            .int_hi
            .wrapping_add(x_hi)
            .wrapping_add(i64::from(carry));
    }

    #[inline]
    pub fn add_i128(&mut self, x: i128) {
        self.non_null += 1;
        self.add_i128_only(x);
    }

    /// Returns the exact `i128` total when the 192-bit sum fits in `i128`, else `None`.
    #[inline]
    pub fn exact_i128(&self) -> Option<i128> {
        let signed = self.int_lo.cast_signed();
        if (self.int_hi == 0 && signed >= 0) || (self.int_hi == -1 && signed < 0) {
            Some(signed)
        } else {
            None
        }
    }
}

/// Accumulates `col` into `sums[group[k]]` for every selected row `rows[k]`, in row order.
pub fn accumulate(col: &Column, rows: &[usize], group: &[u32], sums: &mut [Sums]) {
    // Every row (the rows ascend, so as many as the column holds are all of it): read in place.
    if rows.len() == col.len() {
        debug_assert!(
            rows.iter().enumerate().all(|(i, r)| i == *r),
            "ascending rows"
        );
        accumulate_whole(col, group, sums);
        return;
    }
    let valid = col.validity();
    match col.data() {
        ColumnVec::Int16(v) => {
            for (&r, &g) in rows.iter().zip(group) {
                if valid[r] {
                    sums[g as usize].add_i128(i128::from(v[r]));
                }
            }
        }
        ColumnVec::Int32(v) => {
            for (&r, &g) in rows.iter().zip(group) {
                if valid[r] {
                    sums[g as usize].add_i128(i128::from(v[r]));
                }
            }
        }
        ColumnVec::Int64(v) => {
            for (&r, &g) in rows.iter().zip(group) {
                if valid[r] {
                    sums[g as usize].add_i128(i128::from(v[r]));
                }
            }
        }
        ColumnVec::Int128(v) => {
            for (&r, &g) in rows.iter().zip(group) {
                if valid[r] {
                    sums[g as usize].add_i128(v[r]);
                }
            }
        }
        ColumnVec::Float32(v) => {
            for (&r, &g) in rows.iter().zip(group) {
                if valid[r] {
                    let s = &mut sums[g as usize];
                    let fx = v[r].get();
                    s.non_null += 1;
                    s.float32 += fx;
                    s.float += f64::from(fx);
                }
            }
        }
        ColumnVec::Float64(v) => {
            for (&r, &g) in rows.iter().zip(group) {
                if valid[r] {
                    let s = &mut sums[g as usize];
                    s.non_null += 1;
                    s.float += v[r].get();
                }
            }
        }
        _ => {
            for (&r, &g) in rows.iter().zip(group) {
                if valid[r] {
                    sums[g as usize].non_null += 1;
                }
            }
        }
    }
}

/// Accumulates every row of `col` into `sums[group[i]]`, in row order, without a row index list.
pub fn accumulate_whole(col: &Column, group: &[u32], sums: &mut [Sums]) {
    let valid = col.validity();
    let whole = all_valid(valid);
    match col.data() {
        ColumnVec::Int16(v) if whole => {
            for (&x, &g) in v.iter().zip(group) {
                sums[g as usize].add_i128(i128::from(x));
            }
        }
        ColumnVec::Int32(v) if whole => {
            for (&x, &g) in v.iter().zip(group) {
                sums[g as usize].add_i128(i128::from(x));
            }
        }
        ColumnVec::Int64(v) if whole => {
            for (&x, &g) in v.iter().zip(group) {
                sums[g as usize].add_i128(i128::from(x));
            }
        }
        ColumnVec::Int128(v) if whole => {
            for (&x, &g) in v.iter().zip(group) {
                sums[g as usize].add_i128(x);
            }
        }
        ColumnVec::Float32(v) if whole => {
            for (&x, &g) in v.iter().zip(group) {
                let s = &mut sums[g as usize];
                let fx = x.get();
                s.non_null += 1;
                s.float32 += fx;
                s.float += f64::from(fx);
            }
        }
        ColumnVec::Float64(v) if whole => {
            for (&x, &g) in v.iter().zip(group) {
                let s = &mut sums[g as usize];
                s.non_null += 1;
                s.float += x.get();
            }
        }
        ColumnVec::Int16(v) => {
            for ((&x, &ok), &g) in v.iter().zip(valid).zip(group) {
                if ok {
                    sums[g as usize].add_i128(i128::from(x));
                }
            }
        }
        ColumnVec::Int32(v) => {
            for ((&x, &ok), &g) in v.iter().zip(valid).zip(group) {
                if ok {
                    sums[g as usize].add_i128(i128::from(x));
                }
            }
        }
        ColumnVec::Int64(v) => {
            for ((&x, &ok), &g) in v.iter().zip(valid).zip(group) {
                if ok {
                    sums[g as usize].add_i128(i128::from(x));
                }
            }
        }
        ColumnVec::Int128(v) => {
            for ((&x, &ok), &g) in v.iter().zip(valid).zip(group) {
                if ok {
                    sums[g as usize].add_i128(x);
                }
            }
        }
        ColumnVec::Float32(v) => {
            for ((&x, &ok), &g) in v.iter().zip(valid).zip(group) {
                if ok {
                    let s = &mut sums[g as usize];
                    let fx = x.get();
                    s.non_null += 1;
                    s.float32 += fx;
                    s.float += f64::from(fx);
                }
            }
        }
        ColumnVec::Float64(v) => {
            for ((&x, &ok), &g) in v.iter().zip(valid).zip(group) {
                if ok {
                    let s = &mut sums[g as usize];
                    s.non_null += 1;
                    s.float += x.get();
                }
            }
        }
        _ if whole => {
            for &g in group {
                sums[g as usize].non_null += 1;
            }
        }
        _ => {
            for (&ok, &g) in valid.iter().zip(group) {
                if ok {
                    sums[g as usize].non_null += 1;
                }
            }
        }
    }
}

/// [`accumulate`] of every row of `col` into one group: the column read in place, no row list
/// and no group per row. A float sum adds in row order, as the per-row fold.
pub fn accumulate_all(col: &Column, sums: &mut Sums) {
    let valid = col.validity();
    let whole = all_valid(valid);
    let n = i64::try_from(valid.len()).expect("a batch's rows fit i64");
    match col.data() {
        ColumnVec::Int16(v) if whole => {
            sums.non_null += n;
            sums.add_i128_only(v.iter().map(|x| i128::from(*x)).sum::<i128>());
        }
        ColumnVec::Int32(v) if whole => {
            sums.non_null += n;
            sums.add_i128_only(v.iter().map(|x| i128::from(*x)).sum::<i128>());
        }
        ColumnVec::Int64(v) if whole => {
            sums.non_null += n;
            sums.add_i128_only(v.iter().map(|x| i128::from(*x)).sum::<i128>());
        }
        ColumnVec::Int128(v) if whole => {
            for &x in v {
                sums.add_i128(x);
            }
        }
        ColumnVec::Float32(v) if whole => {
            sums.non_null += n;
            let mut total32 = sums.float32;
            let mut total64 = sums.float;
            for x in v {
                let fx = x.get();
                total32 += fx;
                total64 += f64::from(fx);
            }
            sums.float32 = total32;
            sums.float = total64;
        }
        ColumnVec::Float64(v) if whole => {
            sums.non_null += n;
            let mut total = sums.float;
            for x in v {
                total += x.get();
            }
            sums.float = total;
        }
        ColumnVec::Int16(v) => {
            for (x, ok) in v.iter().zip(valid) {
                if *ok {
                    sums.add_i128(i128::from(*x));
                }
            }
        }
        ColumnVec::Int32(v) => {
            for (x, ok) in v.iter().zip(valid) {
                if *ok {
                    sums.add_i128(i128::from(*x));
                }
            }
        }
        ColumnVec::Int64(v) => {
            for (x, ok) in v.iter().zip(valid) {
                if *ok {
                    sums.add_i128(i128::from(*x));
                }
            }
        }
        ColumnVec::Int128(v) => {
            for (&x, &ok) in v.iter().zip(valid) {
                if ok {
                    sums.add_i128(x);
                }
            }
        }
        ColumnVec::Float32(v) => {
            for (x, ok) in v.iter().zip(valid) {
                if *ok {
                    let fx = x.get();
                    sums.non_null += 1;
                    sums.float32 += fx;
                    sums.float += f64::from(fx);
                }
            }
        }
        ColumnVec::Float64(v) => {
            for (x, ok) in v.iter().zip(valid) {
                if *ok {
                    sums.non_null += 1;
                    sums.float += x.get();
                }
            }
        }
        _ => {
            let some = valid.iter().filter(|ok| **ok).count();
            sums.non_null += i64::try_from(some).expect("a batch's rows fit i64");
        }
    }
}

/// Typed per-group running `MIN` / `MAX` accumulator.
///
/// Avoids per-row `Value` allocation for `I64` (`Int64`, `Decimal`, `Date`, `Timestamp`),
/// `Float64`, and `Bool` columns, and compares strings in place for `Text` and `Dict` columns.
/// Unset `I64` / `F64` slots are initialized to the identity extreme (`i64::MAX` / `i64::MIN`,
/// `F64::new(f64::NAN)` / `F64::new(f64::NEG_INFINITY)` per ADR-0010 total order) so once
/// `unset == 0` whole-batch non-NULL folds run branchlessly without touching `valid`.
#[derive(Clone, Debug)]
pub enum Extremes {
    /// `Int64`, `Decimal`, `Date`, `Timestamp` (physical `i64` order equals logical order).
    I64 {
        values: Vec<i64>,
        valid: Vec<bool>,
        unset: usize,
        is_min: bool,
    },
    /// `Float64` (canonical `F64` total order, ADR-0010).
    F64 {
        values: Vec<F64>,
        valid: Vec<bool>,
        unset: usize,
        is_min: bool,
    },
    /// `Bool`.
    Bool { values: Vec<bool>, valid: Vec<bool> },
    /// `Text` / `Dict` / fallback (`Value::Null` when no non-NULL input has been seen).
    Generic(Vec<Value>),
}

impl Extremes {
    /// An empty accumulator for `data_type` (`is_min` = `true` for `MIN`, `false` for `MAX`).
    pub fn new(data_type: DataType, is_min: bool) -> Self {
        if matches!(
            data_type.physical(),
            PhysicalType::I16 | PhysicalType::I32 | PhysicalType::I64
        ) {
            Self::I64 {
                values: Vec::new(),
                valid: Vec::new(),
                unset: 0,
                is_min,
            }
        } else if data_type == DataType::Float64 {
            Self::F64 {
                values: Vec::new(),
                valid: Vec::new(),
                unset: 0,
                is_min,
            }
        } else if data_type == DataType::Bool {
            Self::Bool {
                values: Vec::new(),
                valid: Vec::new(),
            }
        } else {
            Self::Generic(Vec::new())
        }
    }

    /// Appends one uninitialized (NULL) group slot.
    pub fn push_group(&mut self) {
        match self {
            Self::I64 {
                values,
                valid,
                unset,
                is_min,
            } => {
                values.push(if *is_min { i64::MAX } else { i64::MIN });
                valid.push(false);
                *unset += 1;
            }
            Self::F64 {
                values,
                valid,
                unset,
                is_min,
            } => {
                // ADR-0010 total order: `-inf` is the smallest `F64` and canonical `NaN` is the
                // largest, so each is an exact identity for `max` / `min`.
                values.push(if *is_min {
                    F64::new(f64::NAN)
                } else {
                    F64::new(f64::NEG_INFINITY)
                });
                valid.push(false);
                *unset += 1;
            }
            Self::Bool { values, valid } => {
                values.push(false);
                valid.push(false);
            }
            Self::Generic(v) => v.push(Value::Null),
        }
    }

    /// [`Extremes::accumulate`] of every row of `col` into group 0, for a column of integers
    /// or floats: the column's extreme in place, then one comparison with the group's.
    /// `false` (nothing done) for any other column.
    pub fn accumulate_all(&mut self, col: &Column, is_min: bool) -> bool {
        fn extreme<T: Copy + Ord>(src: &[T], valid: &[bool], is_min: bool) -> Option<T> {
            if all_valid(valid) {
                // A fold without an early exit (it compiles to a conditional move a value).
                // Four extremes side by side (one is a chain of comparisons, each waiting
                // for the one before it), then theirs.
                let first = *src.first()?;
                let pick = |m: T, x: T| if is_min { m.min(x) } else { m.max(x) };
                let mut lanes = [first; 4];
                let (fours, rest) = src.as_chunks::<4>();
                for four in fours {
                    for (lane, x) in lanes.iter_mut().zip(four) {
                        *lane = pick(*lane, *x);
                    }
                }
                Some(lanes.iter().chain(rest).fold(first, |m, x| pick(m, *x)))
            } else {
                let some = src
                    .iter()
                    .zip(valid)
                    .filter(|(_, ok)| **ok)
                    .map(|(x, _)| *x);
                if is_min { some.min() } else { some.max() }
            }
        }
        fn keep<T: Copy + Ord>(
            value: &mut T,
            valid: &mut bool,
            unset: &mut usize,
            x: Option<T>,
            is_min: bool,
        ) {
            if let Some(x) = x {
                if !*valid {
                    *value = x;
                    *valid = true;
                    *unset -= 1;
                } else if if is_min { x < *value } else { x > *value } {
                    *value = x;
                }
            }
        }
        let src_valid = col.validity();
        match (self, col.data()) {
            (
                Self::I64 {
                    values,
                    valid,
                    unset,
                    is_min: stored_min,
                },
                ColumnVec::Int16(src),
            ) => {
                debug_assert_eq!(*stored_min, is_min);
                let x = extreme(src, src_valid, is_min).map(i64::from);
                keep(&mut values[0], &mut valid[0], unset, x, is_min);
                true
            }
            (
                Self::I64 {
                    values,
                    valid,
                    unset,
                    is_min: stored_min,
                },
                ColumnVec::Int32(src),
            ) => {
                debug_assert_eq!(*stored_min, is_min);
                let x = extreme(src, src_valid, is_min).map(i64::from);
                keep(&mut values[0], &mut valid[0], unset, x, is_min);
                true
            }
            (
                Self::I64 {
                    values,
                    valid,
                    unset,
                    is_min: stored_min,
                },
                ColumnVec::Int64(src),
            ) => {
                debug_assert_eq!(*stored_min, is_min);
                let x = extreme(src, src_valid, is_min);
                keep(&mut values[0], &mut valid[0], unset, x, is_min);
                true
            }
            (
                Self::F64 {
                    values,
                    valid,
                    unset,
                    is_min: stored_min,
                },
                ColumnVec::Float64(src),
            ) => {
                debug_assert_eq!(*stored_min, is_min);
                let x = extreme(src, src_valid, is_min);
                keep(&mut values[0], &mut valid[0], unset, x, is_min);
                true
            }
            _ => false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn accumulate_int_whole<T: Copy + Into<i64>>(
        src: &[T],
        src_valid: &[bool],
        whole_valid: bool,
        group: &[u32],
        is_min: bool,
        values: &mut [i64],
        valid: &mut [bool],
        unset: &mut usize,
    ) {
        if whole_valid {
            if *unset == 0 {
                if is_min {
                    for (&x, &g) in src.iter().zip(group) {
                        let m = &mut values[g as usize];
                        *m = (*m).min(x.into());
                    }
                } else {
                    for (&x, &g) in src.iter().zip(group) {
                        let m = &mut values[g as usize];
                        *m = (*m).max(x.into());
                    }
                }
            } else if is_min {
                for (&x, &g) in src.iter().zip(group) {
                    let idx = g as usize;
                    values[idx] = values[idx].min(x.into());
                    if !valid[idx] {
                        valid[idx] = true;
                        *unset -= 1;
                    }
                }
            } else {
                for (&x, &g) in src.iter().zip(group) {
                    let idx = g as usize;
                    values[idx] = values[idx].max(x.into());
                    if !valid[idx] {
                        valid[idx] = true;
                        *unset -= 1;
                    }
                }
            }
        } else if is_min {
            for ((&x, &ok), &g) in src.iter().zip(src_valid).zip(group) {
                if ok {
                    let idx = g as usize;
                    values[idx] = values[idx].min(x.into());
                    if !valid[idx] {
                        valid[idx] = true;
                        *unset -= 1;
                    }
                }
            }
        } else {
            for ((&x, &ok), &g) in src.iter().zip(src_valid).zip(group) {
                if ok {
                    let idx = g as usize;
                    values[idx] = values[idx].max(x.into());
                    if !valid[idx] {
                        valid[idx] = true;
                        *unset -= 1;
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn accumulate_int_rows<T: Copy + Into<i64>>(
        src: &[T],
        src_valid: &[bool],
        rows: &[usize],
        group: &[u32],
        is_min: bool,
        values: &mut [i64],
        valid: &mut [bool],
        unset: &mut usize,
    ) {
        for (&r, &g) in rows.iter().zip(group) {
            if !src_valid[r] {
                continue;
            }
            let x = src[r].into();
            let idx = g as usize;
            if is_min {
                values[idx] = values[idx].min(x);
            } else {
                values[idx] = values[idx].max(x);
            }
            if !valid[idx] {
                valid[idx] = true;
                *unset -= 1;
            }
        }
    }

    /// Accumulates every row of `col` into `self` for each group `group[i]` without a row list.
    pub fn accumulate_whole(
        &mut self,
        col: &Column,
        group: &[u32],
        is_min: bool,
        mem: &crate::meter::Meter<'_>,
    ) {
        let src_valid = col.validity();
        let whole_valid = all_valid(src_valid);
        match (self, col.data()) {
            (
                Self::I64 {
                    values,
                    valid,
                    unset,
                    is_min: stored_min,
                },
                ColumnVec::Int16(src),
            ) => {
                debug_assert_eq!(*stored_min, is_min);
                Self::accumulate_int_whole(
                    src,
                    src_valid,
                    whole_valid,
                    group,
                    is_min,
                    values,
                    valid,
                    unset,
                );
            }
            (
                Self::I64 {
                    values,
                    valid,
                    unset,
                    is_min: stored_min,
                },
                ColumnVec::Int32(src),
            ) => {
                debug_assert_eq!(*stored_min, is_min);
                Self::accumulate_int_whole(
                    src,
                    src_valid,
                    whole_valid,
                    group,
                    is_min,
                    values,
                    valid,
                    unset,
                );
            }
            (
                Self::I64 {
                    values,
                    valid,
                    unset,
                    is_min: stored_min,
                },
                ColumnVec::Int64(src),
            ) => {
                debug_assert_eq!(*stored_min, is_min);
                Self::accumulate_int_whole(
                    src,
                    src_valid,
                    whole_valid,
                    group,
                    is_min,
                    values,
                    valid,
                    unset,
                );
            }
            (
                Self::F64 {
                    values,
                    valid,
                    unset,
                    is_min: stored_min,
                },
                ColumnVec::Float64(src),
            ) => {
                debug_assert_eq!(*stored_min, is_min);
                if whole_valid {
                    if *unset == 0 {
                        if is_min {
                            for (&x, &g) in src.iter().zip(group) {
                                let m = &mut values[g as usize];
                                *m = (*m).min(x);
                            }
                        } else {
                            for (&x, &g) in src.iter().zip(group) {
                                let m = &mut values[g as usize];
                                *m = (*m).max(x);
                            }
                        }
                    } else if is_min {
                        for (&x, &g) in src.iter().zip(group) {
                            let idx = g as usize;
                            values[idx] = values[idx].min(x);
                            if !valid[idx] {
                                valid[idx] = true;
                                *unset -= 1;
                            }
                        }
                    } else {
                        for (&x, &g) in src.iter().zip(group) {
                            let idx = g as usize;
                            values[idx] = values[idx].max(x);
                            if !valid[idx] {
                                valid[idx] = true;
                                *unset -= 1;
                            }
                        }
                    }
                } else if is_min {
                    for ((&x, &ok), &g) in src.iter().zip(src_valid).zip(group) {
                        if ok {
                            let idx = g as usize;
                            values[idx] = values[idx].min(x);
                            if !valid[idx] {
                                valid[idx] = true;
                                *unset -= 1;
                            }
                        }
                    }
                } else {
                    for ((&x, &ok), &g) in src.iter().zip(src_valid).zip(group) {
                        if ok {
                            let idx = g as usize;
                            values[idx] = values[idx].max(x);
                            if !valid[idx] {
                                valid[idx] = true;
                                *unset -= 1;
                            }
                        }
                    }
                }
            }
            (Self::Bool { values, valid }, ColumnVec::Bool(src)) => {
                for ((&x, &ok), &g) in src.iter().zip(src_valid).zip(group) {
                    if !ok {
                        continue;
                    }
                    let idx = g as usize;
                    if !valid[idx]
                        || if is_min {
                            !x && values[idx]
                        } else {
                            x && !values[idx]
                        }
                    {
                        values[idx] = x;
                        valid[idx] = true;
                    }
                }
            }
            (Self::Generic(out), ColumnVec::Dict(d)) => {
                for ((&code, &ok), &g) in d.codes.iter().zip(src_valid).zip(group) {
                    if !ok {
                        continue;
                    }
                    let s = d.string(code);
                    let cur = &mut out[g as usize];
                    let take = match cur {
                        Value::Null => true,
                        Value::Text(prev) => {
                            if is_min {
                                s.as_ref() < prev.as_ref()
                            } else {
                                s.as_ref() > prev.as_ref()
                            }
                        }
                        _ => true,
                    };
                    if take {
                        let delta = s.len().saturating_sub(cur.heap_bytes());
                        if delta > 0 {
                            mem.charge(delta);
                            if mem.is_refused() {
                                return;
                            }
                        }
                        *cur = Value::Text(Arc::clone(s));
                    }
                }
            }
            (Self::Generic(out), ColumnVec::Text(src)) => {
                for ((s, &ok), &g) in src.iter().zip(src_valid).zip(group) {
                    if !ok {
                        continue;
                    }
                    let cur = &mut out[g as usize];
                    let take = match cur {
                        Value::Null => true,
                        Value::Text(prev) => {
                            if is_min {
                                s.as_ref() < prev.as_ref()
                            } else {
                                s.as_ref() > prev.as_ref()
                            }
                        }
                        _ => true,
                    };
                    if take {
                        let delta = s.len().saturating_sub(cur.heap_bytes());
                        if delta > 0 {
                            mem.charge(delta);
                            if mem.is_refused() {
                                return;
                            }
                        }
                        *cur = Value::Text(Arc::clone(s));
                    }
                }
            }
            (Self::Generic(out), _) => {
                for (r, (&ok, &g)) in src_valid.iter().zip(group).enumerate() {
                    if !ok {
                        continue;
                    }
                    let v = col.get(r);
                    let cur = &mut out[g as usize];
                    let take = *cur == Value::Null || if is_min { v < *cur } else { v > *cur };
                    if take {
                        let delta = v.heap_bytes().saturating_sub(cur.heap_bytes());
                        if delta > 0 {
                            mem.charge(delta);
                            if mem.is_refused() {
                                return;
                            }
                        }
                        *cur = v;
                    }
                }
            }
            _ => unreachable!("Extremes variant matches column physical type"),
        }
    }

    /// Accumulates `col` into `self` for each selected row `rows[k]` and group `group[k]`.
    pub fn accumulate(
        &mut self,
        col: &Column,
        rows: &[usize],
        group: &[u32],
        is_min: bool,
        mem: &crate::meter::Meter<'_>,
    ) {
        if rows.len() == col.len() {
            debug_assert!(
                rows.iter().enumerate().all(|(i, r)| i == *r),
                "ascending rows"
            );
            self.accumulate_whole(col, group, is_min, mem);
            return;
        }
        let src_valid = col.validity();
        match (self, col.data()) {
            (
                Self::I64 {
                    values,
                    valid,
                    unset,
                    is_min: stored_min,
                },
                ColumnVec::Int16(src),
            ) => {
                debug_assert_eq!(*stored_min, is_min);
                Self::accumulate_int_rows(
                    src, src_valid, rows, group, is_min, values, valid, unset,
                );
            }
            (
                Self::I64 {
                    values,
                    valid,
                    unset,
                    is_min: stored_min,
                },
                ColumnVec::Int32(src),
            ) => {
                debug_assert_eq!(*stored_min, is_min);
                Self::accumulate_int_rows(
                    src, src_valid, rows, group, is_min, values, valid, unset,
                );
            }
            (
                Self::I64 {
                    values,
                    valid,
                    unset,
                    is_min: stored_min,
                },
                ColumnVec::Int64(src),
            ) => {
                debug_assert_eq!(*stored_min, is_min);
                Self::accumulate_int_rows(
                    src, src_valid, rows, group, is_min, values, valid, unset,
                );
            }
            (
                Self::F64 {
                    values,
                    valid,
                    unset,
                    is_min: stored_min,
                },
                ColumnVec::Float64(src),
            ) => {
                debug_assert_eq!(*stored_min, is_min);
                for (&r, &g) in rows.iter().zip(group) {
                    if !src_valid[r] {
                        continue;
                    }
                    let x = src[r];
                    let idx = g as usize;
                    if is_min {
                        values[idx] = values[idx].min(x);
                    } else {
                        values[idx] = values[idx].max(x);
                    }
                    if !valid[idx] {
                        valid[idx] = true;
                        *unset -= 1;
                    }
                }
            }
            (Self::Bool { values, valid }, ColumnVec::Bool(src)) => {
                for (&r, &g) in rows.iter().zip(group) {
                    if !src_valid[r] {
                        continue;
                    }
                    let x = src[r];
                    let idx = g as usize;
                    if !valid[idx]
                        || if is_min {
                            !x && values[idx]
                        } else {
                            x && !values[idx]
                        }
                    {
                        values[idx] = x;
                        valid[idx] = true;
                    }
                }
            }
            (Self::Generic(out), ColumnVec::Dict(d)) => {
                for (&r, &g) in rows.iter().zip(group) {
                    if !src_valid[r] {
                        continue;
                    }
                    let s = d.string(d.codes[r]);
                    let cur = &mut out[g as usize];
                    let take = match cur {
                        Value::Null => true,
                        Value::Text(prev) => {
                            if is_min {
                                s.as_ref() < prev.as_ref()
                            } else {
                                s.as_ref() > prev.as_ref()
                            }
                        }
                        _ => true,
                    };
                    if take {
                        let delta = s.len().saturating_sub(cur.heap_bytes());
                        if delta > 0 {
                            mem.charge(delta);
                            if mem.is_refused() {
                                return;
                            }
                        }
                        *cur = Value::Text(Arc::clone(s));
                    }
                }
            }
            (Self::Generic(out), ColumnVec::Text(src)) => {
                for (&r, &g) in rows.iter().zip(group) {
                    if !src_valid[r] {
                        continue;
                    }
                    let s = &src[r];
                    let cur = &mut out[g as usize];
                    let take = match cur {
                        Value::Null => true,
                        Value::Text(prev) => {
                            if is_min {
                                s.as_ref() < prev.as_ref()
                            } else {
                                s.as_ref() > prev.as_ref()
                            }
                        }
                        _ => true,
                    };
                    if take {
                        let delta = s.len().saturating_sub(cur.heap_bytes());
                        if delta > 0 {
                            mem.charge(delta);
                            if mem.is_refused() {
                                return;
                            }
                        }
                        *cur = Value::Text(Arc::clone(s));
                    }
                }
            }
            (Self::Generic(out), _) => {
                for (&r, &g) in rows.iter().zip(group) {
                    if !src_valid[r] {
                        continue;
                    }
                    let v = col.get(r);
                    let cur = &mut out[g as usize];
                    let take = *cur == Value::Null || if is_min { v < *cur } else { v > *cur };
                    if take {
                        let delta = v.heap_bytes().saturating_sub(cur.heap_bytes());
                        if delta > 0 {
                            mem.charge(delta);
                            if mem.is_refused() {
                                return;
                            }
                        }
                        *cur = v;
                    }
                }
            }
            _ => unreachable!("Extremes variant matches column physical type"),
        }
    }

    /// Consumes the accumulator into a typed output [`Column`] of type `out_type`.
    #[allow(clippy::cast_possible_truncation)]
    pub fn into_column(self, out_type: DataType) -> Column {
        match self {
            Self::I64 { values, valid, .. } => match out_type.physical() {
                PhysicalType::I16 => Column::typed(
                    out_type,
                    ColumnVec::Int16(values.into_iter().map(|x| x as i16).collect()),
                    valid,
                ),
                PhysicalType::I32 => Column::typed(
                    out_type,
                    ColumnVec::Int32(values.into_iter().map(|x| x as i32).collect()),
                    valid,
                ),
                _ => Column::typed(out_type, ColumnVec::Int64(values), valid),
            },
            Self::F64 { values, valid, .. } => {
                Column::typed(out_type, ColumnVec::Float64(values), valid)
            }
            Self::Bool { values, valid } => Column::typed(out_type, ColumnVec::Bool(values), valid),
            Self::Generic(v) => {
                let mut col = Column::with_capacity(out_type, v.len());
                for x in &v {
                    col.push(x);
                }
                col
            }
        }
    }
}

pub use rizzdb_core::hash::{FxHasher, FxMap};

/// Group keys (one `Vec<Value>` per group, in first-seen order) and the group of each
/// selected row. Each key column is grouped typed (`assign`: `Dict` codes, `Int64`, `Text`)
/// and several columns' groups are combined pairwise, so a key is built once per group, not per
/// row.
/// How the output columns were built: `moved + gathered` is the number of output columns for
/// a non-empty result and 0 for an empty one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Moves {
    /// Columns moved whole.
    pub moved: u32,
    /// Columns gathered row by row.
    pub gathered: u32,
}

/// `sel` stably sorted by the sort keys (output position → `outputs[position]`) with the typed
/// slot comparator; unchanged without keys. Ties keep their order in `sel` (`RowId` order, or
/// group-key order for aggregates).
pub fn order_rows(
    outputs: &[&Column],
    order_by: &[(usize, Order)],
    mut sel: Vec<usize>,
) -> Vec<usize> {
    if order_by.is_empty() {
        return sel;
    }
    let keys: Vec<(&Column, Order)> = order_by.iter().map(|(p, o)| (outputs[*p], *o)).collect();
    sel.sort_by(|&a, &b| {
        for (col, order) in &keys {
            let o = cmp_slots_order(col, a, b, *order);
            if o != Ordering::Equal {
                return o;
            }
        }
        Ordering::Equal
    });
    sel
}

/// The first `limit` of `rows` (`limit < rows.len()`) in the order of the sort keys, ties
/// by `tie` (a total order of the rows), found by selection instead of a sort of every row.
pub fn top_rows_by(
    outputs: &[&Column],
    order_by: &[(usize, Order)],
    mut rows: Vec<usize>,
    limit: usize,
    tie: impl Fn(&usize, &usize) -> Ordering,
) -> Vec<usize> {
    if limit == 0 {
        return Vec::new();
    }
    let keys: Vec<(&Column, Order)> = order_by.iter().map(|(p, o)| (outputs[*p], *o)).collect();
    // Many rows for few: with a first key of integers without a NULL, the rows whose key is
    // at least as good as the `limit`-th best are found on the integers alone; the full
    // order is then taken among those.
    if let Some((col, order)) = keys.first()
        && let ColumnVec::Int64(v) = col.data()
        && rows.len() >= 1024
        && rows.len() / 8 >= limit
        && all_valid(col.validity())
    {
        let desc = order.is_desc();
        let mut firsts: Vec<i64> = rows.iter().map(|r| v[*r]).collect();
        let (_, bound, _) = if desc {
            firsts.select_nth_unstable_by(limit - 1, |a, b| b.cmp(a))
        } else {
            firsts.select_nth_unstable(limit - 1)
        };
        let bound = *bound;
        rows.retain(|r| if desc { v[*r] >= bound } else { v[*r] <= bound });
    }
    let cmp = |x: &usize, y: &usize| {
        for (col, order) in &keys {
            let o = cmp_slots_order(col, *x, *y, *order);
            if o != Ordering::Equal {
                return o;
            }
        }
        tie(x, y)
    };
    if rows.len() > limit {
        rows.select_nth_unstable_by(limit - 1, cmp);
        rows.truncate(limit);
    }
    rows.sort_unstable_by(cmp);
    rows
}

/// The output batch: `columns[positions[k]]` for every output position `k`, at the rows of
/// `order`. When `order` is the identity over all `len` rows the columns are moved (no copy),
/// otherwise each is gathered once; no batch if `order` is empty.
pub fn emit(
    mut columns: Vec<Column>,
    len: usize,
    positions: &[usize],
    order: &[usize],
) -> (Option<ResultBatch>, Moves) {
    if order.is_empty() {
        return (None, Moves::default());
    }
    let n = u32::try_from(positions.len()).expect("output columns fit in u32");
    let identity = order.len() == len && order.iter().enumerate().all(|(i, &r)| i == r);
    if identity {
        // SQL queries may project the same input column more than once (`SELECT a, a`).
        // Move each column on its last use and clone on earlier uses so `ResultBatch::new`
        // never receives a drained placeholder column.
        let mut remaining = vec![0usize; columns.len()];
        for &p in positions {
            remaining[p] += 1;
        }
        let mut moved = 0u32;
        let mut gathered = 0u32;
        let out = positions
            .iter()
            .map(|&p| {
                remaining[p] -= 1;
                if remaining[p] == 0 {
                    moved += 1;
                    std::mem::replace(&mut columns[p], Column::empty(DataType::Bool))
                } else {
                    gathered += 1;
                    columns[p].clone()
                }
            })
            .collect();
        (Some(ResultBatch::new(out)), Moves { moved, gathered })
    } else {
        let out = positions
            .iter()
            .map(|&p| columns[p].gather(order))
            .collect();
        (
            Some(ResultBatch::new(out)),
            Moves {
                moved: 0,
                gathered: n,
            },
        )
    }
}

#[cfg(test)]
fn group(columns: &[&Column], rows: &[usize]) -> (Vec<Vec<Value>>, Vec<u32>) {
    if columns.is_empty() {
        return group_values(columns, rows);
    }
    let (firsts, group_of) = group_firsts(columns, rows);
    let keys: Vec<Vec<Value>> = firsts
        .iter()
        .map(|r| columns.iter().map(|c| c.get(*r)).collect())
        .collect();
    count_group_keys(keys.len());
    (keys, group_of)
}

/// `group` without the keys: the first selected row of each group (first-seen order) and
/// the group of each selected row, for at least one key column.
pub fn group_firsts(columns: &[&Column], rows: &[usize]) -> (Vec<usize>, Vec<u32>) {
    let (first, rest) = columns.split_first().expect("a key column");
    let (mut firsts, mut group_of) = assign(first, rows);
    for col in rest {
        let (more, other) = assign(col, rows);
        let width = more.len() as u64;
        // The pair of two local groups as one number; small products index an array.
        let pairs = firsts.len() as u64 * width;
        let mut dense = if pairs <= 1 << 16 {
            vec![u32::MAX; usize::try_from(pairs).expect("at most 65536")]
        } else {
            Vec::new()
        };
        let mut sparse: FxMap<u64, u32> = FxMap::default();
        let mut combined = Vec::new();
        for (j, (g, o)) in group_of.iter_mut().zip(&other).enumerate() {
            let pair = u64::from(*g) * width + u64::from(*o);
            let next = u32::try_from(combined.len()).expect("groups fit in u32");
            let slot = if dense.is_empty() {
                sparse.entry(pair).or_insert(next)
            } else {
                let slot = &mut dense[usize::try_from(pair).expect("below 65536")];
                if *slot == u32::MAX {
                    *slot = next;
                }
                slot
            };
            if *slot == next {
                combined.push(rows[j]);
            }
            *g = *slot;
        }
        firsts = combined;
    }
    (firsts, group_of)
}

/// The value of slot `r` as it is stored, without a copy of a text (`Physical::Null` for a
/// NULL slot); `None` for a representation only [`Column::get`] reads.
#[inline]
fn slot_physical(col: &Column, r: usize) -> Option<Physical<'_>> {
    if !col.validity()[r] {
        return Some(Physical::Null);
    }
    Some(match col.data() {
        ColumnVec::Int16(v) => Physical::I16(v[r]),
        ColumnVec::Int32(v) => Physical::I32(v[r]),
        ColumnVec::Int64(v) => Physical::I64(v[r]),
        ColumnVec::Int128(v) => Physical::I128(v[r]),
        ColumnVec::Float32(v) => Physical::F32(v[r]),
        ColumnVec::Float64(v) => Physical::F64(v[r]),
        ColumnVec::Bool(v) => Physical::Bool(v[r]),
        ColumnVec::Text(v) => Physical::Text(&v[r]),
        ColumnVec::Dict(d) => Physical::Text(d.string(d.codes[r])),
        _ => return None,
    })
}

/// What a NULL adds to a key's hash.
const NULL_HASH: u64 = 0x6e75_6c6c;

/// One value's part of a key's hash, whatever the values before it: a dictionary column's
/// parts are computed once a code ([`rows_hash`]).
fn value_hash(p: Physical<'_>) -> u64 {
    let mut h = FxHasher::default();
    match p {
        Physical::Null => return NULL_HASH,
        Physical::I16(x) => return i64::from(x) as u64,
        Physical::I32(x) => return i64::from(x) as u64,
        Physical::I64(x) => return x as u64,
        Physical::I128(x) => {
            if let Ok(n) = i64::try_from(x) {
                return n as u64;
            }
            x.hash(&mut h);
        }
        Physical::Bool(b) => return u64::from(b) + 2,
        Physical::F32(x) => x.hash(&mut h),
        Physical::F64(x) => x.hash(&mut h),
        Physical::Text(s) => {
            h.write(s.as_bytes());
            h.write_u64(s.len() as u64);
        }
        Physical::Json(j) => j.hash(&mut h),
        Physical::Bytes(b) => {
            h.write(b);
            h.write_u64(b.len() as u64);
        }
        Physical::Array(a) => a.hash(&mut h),
    }
    h.state()
}

fn hash_physical(h: &mut FxHasher, p: Physical<'_>) {
    h.write_u64(value_hash(p));
}

/// `value_hash` of a text.
pub fn text_hash(s: &str) -> u64 {
    value_hash(Physical::Text(s))
}

/// [`key_hash`] of a single non-NULL `Text` key, without allocating a `Vec<Value>`.
#[inline]
pub fn single_text_key_hash(s: &str) -> u64 {
    let mut h = FxHasher::default();
    h.write_u64(value_hash(Physical::Text(s)));
    h.folded()
}

/// [`key_hash`] of a single non-NULL `I64` key, without allocating a `Vec<Value>`.
#[inline]
pub fn single_i64_key_hash(x: i64) -> u64 {
    let mut h = FxHasher::default();
    h.write_u64(x as u64);
    h.folded()
}

/// [`key_hash`] of a non-NULL `(Text, I64)` (when `text_first`) or `(I64, Text)` pair given the
/// precomputed [`text_hash`] of the text key, without allocating a `Vec<Value>`.
#[inline]
pub fn pair_text_i64_key_hash(th: u64, x: i64, text_first: bool) -> u64 {
    let mut h = FxHasher::default();
    if text_first {
        h.write_u64(th);
        h.write_u64(x as u64);
    } else {
        h.write_u64(x as u64);
        h.write_u64(th);
    }
    h.folded()
}

/// [`key_hash`] of a single `NULL` key, without allocating a `Vec<Value>`.
#[inline]
pub fn single_null_key_hash() -> u64 {
    let mut h = FxHasher::default();
    h.write_u64(NULL_HASH);
    h.folded()
}

/// [`slots_hash`] of each of `rows`, a key column at a time: integers from their slice, a
/// column of dictionary codes from `of_code[k]` where the caller has its codes' hashes
/// ([`text_hash`], for every code of a valid row).
pub fn rows_hash(columns: &[&Column], rows: &[usize], of_code: &[Option<&[u64]>]) -> Vec<u64> {
    let mut hashes = vec![FxHasher::default(); rows.len()];
    for (col, of_code) in columns.iter().zip(of_code) {
        let valid = col.validity();
        match (col.data(), of_code) {
            (ColumnVec::Int64(v), _) => {
                for (h, &r) in hashes.iter_mut().zip(rows) {
                    h.write_u64(if valid[r] { v[r] as u64 } else { NULL_HASH });
                }
            }
            (ColumnVec::Dict(d), Some(of_code)) => {
                for (h, &r) in hashes.iter_mut().zip(rows) {
                    h.write_u64(if valid[r] {
                        of_code[d.codes[r] as usize]
                    } else {
                        NULL_HASH
                    });
                }
            }
            _ => {
                for (h, &r) in hashes.iter_mut().zip(rows) {
                    match slot_physical(col, r) {
                        Some(p) => hash_physical(h, p),
                        None => hash_physical(h, col.get(r).physical()),
                    }
                }
            }
        }
    }
    hashes.iter().map(|h| h.folded()).collect()
}

/// The groups of an aggregation by their keys' hashes: open addressing over slots of a
/// hash's upper half and a group, so a probe reads one slot before it reads a key, and the
/// table grows from the groups' stored hashes without reading a key.
pub struct GroupTable {
    /// `0`: empty; else the hash's upper 32 bits above the group's number plus one.
    slots: rizzdb_core::TrackedVec<u64>,
    /// Each group's hash, in group order.
    hashes: rizzdb_core::TrackedVec<u64>,
}

impl Default for GroupTable {
    fn default() -> Self {
        Self::new(rizzdb_core::ctx::SharedResources::default())
    }
}

impl GroupTable {
    /// Creates an empty group hash table charging its `slots` and `hashes` buffers against `res`.
    #[must_use]
    pub fn new(res: rizzdb_core::ctx::SharedResources) -> Self {
        Self {
            slots: rizzdb_core::TrackedVec::new_query(res.clone()),
            hashes: rizzdb_core::TrackedVec::new_query(res),
        }
    }

    /// The group with `hash` that `is_key` accepts.
    #[inline]
    pub fn find(&self, hash: u64, mut is_key: impl FnMut(usize) -> bool) -> Option<u32> {
        if self.slots.is_empty() {
            return None;
        }
        let mask = self.slots.len() - 1;
        let tag = hash >> 32;
        // Below the table's length.
        #[allow(clippy::cast_possible_truncation)]
        let mut i = hash as usize & mask;
        loop {
            let slot = self.slots[i];
            if slot == 0 {
                return None;
            }
            if slot >> 32 == tag {
                // The lower half: the group plus one.
                #[allow(clippy::cast_possible_truncation)]
                let g = slot as u32 - 1;
                if is_key(g as usize) {
                    return Some(g);
                }
            }
            i = (i + 1) & mask;
        }
    }

    /// Reads the first slot each of `hashes` probes, so the lookups that follow find them in
    /// the processor's cache: the reads do not depend on one another and overlap, where a
    /// lookup after a lookup waits for each slot in turn.
    #[inline]
    pub fn touch(&self, hashes: &[u64]) {
        if self.slots.len() < 1 << 15 {
            return; // a table that small is in the cache
        }
        let mask = self.slots.len() - 1;
        let mut seen = 0;
        for hash in hashes {
            #[allow(clippy::cast_possible_truncation)]
            let i = *hash as usize & mask;
            seen ^= self.slots[i];
        }
        std::hint::black_box(seen);
    }

    /// A new group with `hash`: its number, the count of groups before it.
    ///
    /// # Errors
    ///
    /// Returns `MemoryBudgetExceeded` or `QueryCancelled` if growing `hashes` or rehashing `slots`
    /// exceeds the statement budget (leaving `self` unchanged).
    pub fn try_insert(&mut self, hash: u64) -> rizzdb_core::Result<u32> {
        let g = u32::try_from(self.hashes.len())
            .ok()
            .filter(|g| *g < u32::MAX)
            .expect("groups fit in u32");
        self.hashes.try_reserve(1)?;
        let next_len = self.hashes.len() + 1;
        // At most half full.
        if next_len * 2 > self.slots.len() {
            let len = (self.slots.len() * 2).max(16);
            let mut next_slots = self.slots.new_empty_like();
            next_slots.try_resize(len, 0)?;
            for (existing_g, existing_hash) in self.hashes.iter().enumerate() {
                // Checked above for the last group.
                #[allow(clippy::cast_possible_truncation)]
                Self::place(&mut next_slots, *existing_hash, existing_g as u32);
            }
            Self::place(&mut next_slots, hash, g);
            self.slots = next_slots;
            self.hashes.try_push(hash)?;
        } else {
            self.hashes.try_push(hash)?;
            Self::place(&mut self.slots, hash, g);
        }
        Ok(g)
    }

    fn place(slots: &mut [u64], hash: u64, g: u32) {
        let mask = slots.len() - 1;
        #[allow(clippy::cast_possible_truncation)]
        let mut i = hash as usize & mask;
        while slots[i] != 0 {
            i = (i + 1) & mask;
        }
        slots[i] = (hash >> 32) << 32 | u64::from(g + 1);
    }
}

/// The hash of a group key: the same for the key's values ([`key_hash`]) and for the slots
/// of key columns that hold them ([`slots_hash`]).
pub fn key_hash(key: &[Value]) -> u64 {
    let mut h = FxHasher::default();
    for v in key {
        hash_physical(&mut h, v.physical());
    }
    h.folded()
}

/// [`key_hash`] of row `r` of the key `columns`.
pub fn slots_hash(columns: &[&Column], r: usize) -> u64 {
    let mut h = FxHasher::default();
    for col in columns {
        match slot_physical(col, r) {
            Some(p) => hash_physical(&mut h, p),
            None => hash_physical(&mut h, col.get(r).physical()),
        }
    }
    h.folded()
}

/// Whether slot `r` of `col` holds `v`.
#[inline]
pub fn slot_is(col: &Column, r: usize, v: &Value) -> bool {
    match slot_physical(col, r) {
        Some(p) => p == v.physical_for(col.data_type()),
        None => col.get(r) == *v,
    }
}

/// Whether slot `i` of `a` and slot `j` of `b` hold one value (columns of one type, in any
/// representation: a text and a dictionary code alike).
#[inline]
pub fn slots_same(a: &Column, i: usize, b: &Column, j: usize) -> bool {
    if let (ColumnVec::Int64(x), ColumnVec::Int64(y)) = (a.data(), b.data()) {
        let (valid, other) = (a.validity()[i], b.validity()[j]);
        return valid == other && (!valid || x[i] == y[j]);
    }
    match (slot_physical(a, i), slot_physical(b, j)) {
        // One shared string (a key copied from the rows of another batch): equal without
        // reading it.
        (Some(Physical::Text(x)), Some(Physical::Text(y))) => {
            (x.as_ptr() == y.as_ptr() && x.len() == y.len()) || x == y
        }
        (Some(x), Some(y)) => x == y,
        _ => a.get(i) == b.get(j),
    }
}

/// One key column: the first selected row of each of its groups (first-seen order) and the
/// group of each selected row. NULL is one group of its own.
fn assign(col: &Column, rows: &[usize]) -> (Vec<usize>, Vec<u32>) {
    match col.data() {
        ColumnVec::Dict(d) if d.code_count() <= 2 * rows.len() + 64 => {
            let mut slots = vec![u32::MAX; d.code_count()];
            assign_by(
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
        ColumnVec::Dict(d) => assign_hashed(col, rows, |r| d.codes[r]),
        ColumnVec::Int16(v) => assign_hashed(col, rows, |r| v[r]),
        ColumnVec::Int32(v) => assign_hashed(col, rows, |r| v[r]),
        ColumnVec::Int64(v) => assign_hashed(col, rows, |r| v[r]),
        ColumnVec::Text(v) => assign_hashed(col, rows, |r| v[r].as_ref()),
        ColumnVec::Float32(v) => assign_hashed(col, rows, |r| v[r]),
        ColumnVec::Float64(v) => assign_hashed(col, rows, |r| v[r]),
        ColumnVec::Bool(v) => assign_hashed(col, rows, |r| v[r]),
        _ => assign_hashed(col, rows, |r| col.get(r)),
    }
}

fn assign_hashed<K: Eq + Hash>(
    col: &Column,
    rows: &[usize],
    key: impl Fn(usize) -> K,
) -> (Vec<usize>, Vec<u32>) {
    let mut map: FxMap<K, u32> = FxMap::default();
    assign_by(col, rows, key, |k, next| *map.entry(k).or_insert(next))
}

/// [`assign`] with the column's key of a row and `slot(key, next)`, which returns the key's
/// group, `next` if it is new.
fn assign_by<K>(
    col: &Column,
    rows: &[usize],
    key: impl Fn(usize) -> K,
    mut slot: impl FnMut(K, u32) -> u32,
) -> (Vec<usize>, Vec<u32>) {
    let mut firsts = Vec::new();
    let mut null = None;
    let mut group_of = Vec::with_capacity(rows.len());
    for &r in rows {
        let next = u32::try_from(firsts.len()).expect("groups fit in u32");
        let g = if col.validity()[r] {
            slot(key(r), next)
        } else {
            *null.get_or_insert(next)
        };
        if g == next {
            firsts.push(r);
        }
        group_of.push(g);
    }
    (firsts, group_of)
}

#[cfg(feature = "testing")]
thread_local! {
    /// The `Vec<Value>` group keys this thread's aggregations built (test-only reading,
    /// `group_key_values`). A batch builds one per local group (one per row for several key
    /// columns), and the aggregator one more per new global group.
    static GROUP_KEY_VALUES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(feature = "testing")]
thread_local! {
    /// The rows this thread's aggregations folded by the typed kernel
    /// (test and measurement reading, `kernel_rows`).
    static KERNEL_ROWS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Counts `n` rows folded by the kernel (`KERNEL_ROWS`; a no-op without the `testing`
/// feature).
#[inline]
pub fn count_kernel_rows(n: usize) {
    #[cfg(feature = "testing")]
    KERNEL_ROWS.with(|c| c.set(c.get() + n as u64));
    #[cfg(not(feature = "testing"))]
    let _ = n;
}

/// **Test and measurement only:** the rows the calling thread's aggregations folded by the
/// typed kernel so far.
#[cfg(feature = "testing")]
#[doc(hidden)]
pub fn kernel_rows() -> u64 {
    KERNEL_ROWS.with(std::cell::Cell::get)
}

/// Counts `n` group keys built (`GROUP_KEY_VALUES`; a no-op without the `testing` feature).
#[inline]
pub fn count_group_keys(n: usize) {
    #[cfg(feature = "testing")]
    GROUP_KEY_VALUES.with(|c| c.set(c.get() + n as u64));
    #[cfg(not(feature = "testing"))]
    let _ = n;
}

/// **Test and measurement only:** the `Vec<Value>` group keys the calling thread's
/// aggregations have built so far (`GROUP_KEY_VALUES`).
#[cfg(feature = "testing")]
#[doc(hidden)]
pub fn group_key_values() -> u64 {
    GROUP_KEY_VALUES.with(std::cell::Cell::get)
}

/// Any columns: one `Vec<Value>` key per row (no key column: one group; the oracle of
/// [`group`] in tests).
#[cfg(test)]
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
    use rizzdb_core::{DataType, Dict};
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

    /// `LIKE` over a column equals `LIKE` of each value: Text and Dict (extras, NULLs),
    /// negated or not; another column type is left to the row-by-row evaluation.
    #[test]
    fn like_over_a_column_equals_like_of_each_value() {
        let values = [Some("d"), None, Some("abd"), Some("b"), Some("éd"), None];
        for pattern in ["%d", "b", "_d", "%", "a%d", ""] {
            for negated in [false, true] {
                let expected: Vec<Tri> = values
                    .iter()
                    .map(|v| {
                        let v = v.map_or(Value::Null, Value::text);
                        match rizzdb_core::ast::eval_like(&v, &Value::text(pattern), negated) {
                            Value::Bool(b) => Some(b),
                            _ => None,
                        }
                    })
                    .collect();
                for col in [dict_column(&values), text_column(&values)] {
                    assert_eq!(
                        like_typed(&col, pattern, negated),
                        Some(expected.clone()),
                        "{pattern:?} negated={negated}"
                    );
                }
            }
        }
        assert_eq!(
            like_typed(&Column::empty(DataType::Int64), "%", false),
            None
        );
    }

    /// A list over a column equals the `OR` of its equalities, value by value: integers
    /// with a close list (a bitmap) and a spread one (a table, both ends of the range in
    /// it), dates, floats, texts in both representations and a column the row-by-row
    /// search answers, each with NULL slots, and with and without a NULL in the list.
    #[test]
    fn a_list_over_a_column_equals_the_or_of_its_equalities() {
        fn column(data_type: DataType, values: &[Value]) -> Column {
            let mut col = Column::empty(data_type);
            for v in values {
                col.push(v);
            }
            col
        }
        let or_of = |v: &Value, items: &[Value]| {
            let mut any = Some(false);
            for item in items {
                any = match (any, v.sql_cmp(item).map(|o| o == Ordering::Equal)) {
                    (Some(true), _) | (_, Some(true)) => Some(true),
                    (Some(false), Some(false)) => Some(false),
                    _ => None,
                };
            }
            any
        };
        let mut seed = 0x9E37_79B9_u64;
        let mut next = move || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) as i64
        };
        let ints: Vec<Value> = (0..400)
            .map(|i| match i % 9 {
                0 => Value::Null,
                1 => Value::Int64(i64::MIN),
                2 => Value::Int64(i64::MAX),
                _ => Value::Int64(next() % 300 - 100),
            })
            .collect();
        let close: Vec<Value> = (0..40).map(|_| Value::Int64(next() % 300 - 100)).collect();
        let mut spread: Vec<Value> = (0..40)
            .map(|i| Value::Int64((next() % 300 - 100) * if i % 2 == 0 { 1 } else { 1 << 40 }))
            .collect();
        spread.extend([Value::Int64(i64::MIN), Value::Int64(i64::MAX)]);
        let dates: Vec<Value> = (0..200)
            .map(|i| {
                if i % 7 == 0 {
                    Value::Null
                } else {
                    Value::Date(rizzdb_core::Date::from_days((next() % 50) as i32).unwrap())
                }
            })
            .collect();
        let date_list: Vec<Value> = [3, 3, 17, 44, 60]
            .map(|d| Value::Date(rizzdb_core::Date::from_days(d).unwrap()))
            .to_vec();
        let floats: Vec<Value> = (0..200)
            .map(|i| {
                if i % 5 == 0 {
                    Value::Null
                } else {
                    Value::float((next() % 20) as f64 / 2.0)
                }
            })
            .collect();
        let float_list: Vec<Value> = [0.5, 3.0, 9.5, -1.0].map(Value::float).to_vec();
        let words = [
            Some("d"),
            None,
            Some("abd"),
            Some("b"),
            Some("éd"),
            None,
            Some(""),
        ];
        let texts: Vec<Value> = words
            .iter()
            .map(|w| w.map_or(Value::Null, Value::text))
            .collect();
        let text_list: Vec<Value> = ["b", "éd", "zz", "", "b"].map(Value::text).to_vec();
        let bools = vec![Value::Bool(true), Value::Null, Value::Bool(false)];
        let cases: Vec<(DataType, Column, Vec<Value>, Vec<Value>)> = vec![
            (
                DataType::Int64,
                column(DataType::Int64, &ints),
                ints.clone(),
                close,
            ),
            (
                DataType::Int64,
                column(DataType::Int64, &ints),
                ints.clone(),
                spread,
            ),
            (
                DataType::Date,
                column(DataType::Date, &dates),
                dates,
                date_list,
            ),
            (
                DataType::Float64,
                column(DataType::Float64, &floats),
                floats,
                float_list,
            ),
            (
                DataType::Text,
                text_column(&words),
                texts.clone(),
                text_list.clone(),
            ),
            (DataType::Text, dict_column(&words), texts, text_list),
            (
                DataType::Bool,
                column(DataType::Bool, &bools),
                bools,
                vec![Value::Bool(true)],
            ),
        ];
        for (data_type, col, values, items) in cases {
            for with_null in [false, true] {
                let mut items = items.clone();
                if with_null {
                    items.insert(1, Value::Null);
                }
                let list = InList::new(ColumnId::ZERO, data_type, items.clone());
                assert_eq!(list.has_null(), with_null);
                assert!(list.values().windows(2).all(|w| w[0] < w[1]));
                let expected: Vec<Tri> = values.iter().map(|v| or_of(v, &items)).collect();
                assert_eq!(
                    in_list(&list, &col),
                    expected,
                    "{data_type:?} null={with_null}"
                );
                for (v, want) in values.iter().zip(&expected) {
                    assert_eq!(list.eval(v), want.map_or(Value::Null, Value::Bool), "{v:?}");
                }
            }
        }
    }

    /// The extreme of a whole column (four side by side, then theirs) is the extreme of its
    /// values: integers and floats (NaN, signed zeros, infinities), MIN and MAX, every length
    /// around the lanes, with and without NULLs, added to a group that holds a value or none.
    #[test]
    fn the_extreme_of_a_whole_column_is_the_extreme_of_its_values() {
        use rand::{RngExt, SeedableRng};
        let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(rizzdb_seed::env_seed().unwrap_or(5));
        for n in (0..=13).chain([63, 64, 65, 1000]) {
            for nulls in [false, true] {
                let mut ints = Column::empty(DataType::Int64);
                let mut floats = Column::empty(DataType::Float64);
                for _ in 0..n {
                    let null = nulls && rng.random_bool(0.3);
                    ints.push(&match rng.random_range(0..6) {
                        _ if null => Value::Null,
                        0 => Value::Int64(i64::MIN),
                        1 => Value::Int64(i64::MAX),
                        _ => Value::Int64(rng.random_range(-50..50)),
                    });
                    floats.push(&match rng.random_range(0..7) {
                        _ if null => Value::Null,
                        0 => Value::float(f64::NAN),
                        1 => Value::float(-0.0),
                        2 => Value::float(0.0),
                        3 => Value::float(f64::NEG_INFINITY),
                        _ => Value::float(rng.random_range(-9.0..9.0)),
                    });
                }
                for col in [&ints, &floats] {
                    let values: Vec<Value> = (0..n)
                        .map(|r| col.get(r))
                        .filter(|v| *v != Value::Null)
                        .collect();
                    for is_min in [false, true] {
                        for before in [None, values.first().cloned()] {
                            let mut e = Extremes::new(col.data_type(), is_min);
                            e.push_group();
                            let mut seen = values.clone();
                            if let Some(v) = &before {
                                // The group already holds a value: one row folded first.
                                let mut one = Column::empty(col.data_type());
                                one.push(v);
                                assert!(e.accumulate_all(&one, is_min));
                                seen.push(v.clone());
                            }
                            assert!(e.accumulate_all(col, is_min));
                            let want = if is_min {
                                seen.iter().min()
                            } else {
                                seen.iter().max()
                            };
                            assert_eq!(
                                e.into_column(col.data_type()).get(0),
                                want.cloned().unwrap_or(Value::Null),
                                "n {n} nulls {nulls} min {is_min} {:?}",
                                col.data_type()
                            );
                        }
                    }
                }
            }
        }
    }

    /// Keys that differ in few bits spread over a table's buckets (the hash's low bits) and
    /// its tags (the upper half): texts that differ in their last bytes beside a small
    /// integer, small integers, and integers that differ in high bits only.
    #[test]
    fn key_hashes_spread_over_buckets_and_tags() {
        let texts: Vec<Vec<Value>> = (0..1000)
            .flat_map(|t| {
                (0..10).map(move |g| vec![Value::text(&format!("tag-{t:04}")), Value::Int64(g)])
            })
            .collect();
        let small: Vec<Vec<Value>> = (0..10_000).map(|i| vec![Value::Int64(i)]).collect();
        let high: Vec<Vec<Value>> = (0..10_000).map(|i| vec![Value::Int64(i << 40)]).collect();
        let pairs: Vec<Vec<Value>> = (0..10_000)
            .map(|i| vec![Value::Int64(i / 100), Value::Int64(i % 100)])
            .collect();
        for keys in [texts, small, high, pairs] {
            let hashes: Vec<u64> = keys.iter().map(|k| key_hash(k)).collect();
            let distinct = |f: &dyn Fn(u64) -> u64| {
                let mut seen: Vec<u64> = hashes.iter().map(|h| f(*h)).collect();
                seen.sort_unstable();
                seen.dedup();
                seen.len()
            };
            assert!(distinct(&|h| h >> 32) >= 9_990, "tags of {:?}", keys[1]);
            // 10 000 keys over 32 768 buckets fill about 8 600 when spread evenly.
            let buckets = distinct(&|h| h & 0x7fff);
            assert!(buckets >= 8_200, "{buckets} buckets of {:?}", keys[1]);
        }
    }

    /// The table of groups against a map: keys whose hashes collide in the lower bits (one
    /// probe sequence), in the upper bits (one tag) and in all bits, found again after every
    /// growth, and a key that is not there.
    #[test]
    fn the_table_of_groups_equals_a_map() {
        use rand::{RngExt, SeedableRng};
        let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(rizzdb_seed::env_seed().unwrap_or(3));
        for _ in 0..40 {
            let mut table = GroupTable::default();
            let mut keys: Vec<(u64, u64)> = Vec::new(); // (hash, key), by group
            let mut map: std::collections::HashMap<(u64, u64), u32> = Default::default();
            assert_eq!(table.find(7, |_| true), None);
            let low_bits = rng.random_range(1..12);
            for _ in 0..rng.random_range(0..3000) {
                let hash = match rng.random_range(0..4) {
                    0 => rng.random::<u64>() >> (64 - low_bits) | rng.random::<u64>() << 32,
                    1 => u64::from(rng.random::<u32>()) | 5 << 32,
                    2 => rng.random_range(0..4),
                    _ => rng.random(),
                };
                let key = rng.random_range(0..3);
                let found = table.find(hash, |g| keys[g] == (hash, key));
                assert_eq!(found, map.get(&(hash, key)).copied());
                if found.is_none() {
                    let g = table.try_insert(hash).unwrap();
                    assert_eq!(g as usize, keys.len());
                    keys.push((hash, key));
                    map.insert((hash, key), g);
                }
            }
            let hashes: Vec<u64> = keys.iter().map(|k| k.0).collect();
            table.touch(&hashes);
            for (g, (hash, key)) in keys.iter().enumerate() {
                assert_eq!(
                    table.find(*hash, |o| keys[o] == (*hash, *key)),
                    Some(g as u32)
                );
                assert_eq!(table.find(*hash, |_| false), None);
            }
        }
    }

    #[test]
    fn group_table_enforces_query_budget_and_releases_on_drop() {
        use rizzdb_core::ctx::Resources;
        let ctx = crate::ctx::QueryCtx::new(2048, 0);
        {
            let mut table = GroupTable::new(ctx.tracked_resources());
            let mut inserted = 0u64;
            let mut saw_oom = false;
            for i in 0u64..1000 {
                let h = i.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
                match table.try_insert(h) {
                    Ok(g) => {
                        assert_eq!(u64::from(g), inserted);
                        inserted += 1;
                    }
                    Err(rizzdb_core::Error::MemoryBudgetExceeded { .. }) => {
                        saw_oom = true;
                        break;
                    }
                    Err(e) => panic!("unexpected error: {e:?}"),
                }
            }
            assert!(saw_oom, "tight 2 KiB budget must stop GroupTable growth");
            assert!(inserted > 0 && ctx.used() > 0 && ctx.used() <= 2048);
            // Existing entries remain intact after a refused growth/rehash.
            for i in 0..inserted {
                let h = i.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
                assert_eq!(table.find(h, |g| g as u64 == i), Some(i as u32));
            }
        }
        assert_eq!(ctx.used(), 0, "dropping GroupTable must release all bytes");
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
    fn slow_typed_grouping_equals_generic_grouping() {
        use rand::{RngExt, SeedableRng};
        let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(rizzdb_seed::env_seed().unwrap_or(7));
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
            let mut floats = Column::empty(DataType::Float64);
            let mut bools = Column::empty(DataType::Bool);
            let mut bytes = Column::empty(DataType::Bytes);
            let mut wide_decs = Column::empty(DataType::decimal(25, 5).unwrap());
            for _ in 0..n {
                floats.push(&match rng.random_range(0..8) {
                    0 => Value::Null,
                    1 => Value::float(f64::NAN),
                    2 => Value::float(-0.0),
                    k => Value::float(f64::from(k % 3)),
                });
                bools.push(&match rng.random_range(0..5) {
                    0 => Value::Null,
                    k => Value::Bool(k % 2 == 0),
                });
                bytes.push(&match rng.random_range(0..5) {
                    0 => Value::Null,
                    k => Value::Bytes(Arc::from([k].as_slice())),
                });
                wide_decs.push(&match rng.random_range(0..6) {
                    0 => Value::Null,
                    // Small i64-fitting values stored in an Int128 column must hash and match
                    // identically to their standalone Value::Decimal representation.
                    1 => Value::decimal(0, 5).unwrap(),
                    2 => Value::decimal(100_000, 5).unwrap(),
                    3 => Value::decimal(-42, 5).unwrap(),
                    4 => Value::decimal(1_234_567_890_123_456_789_012_345, 5).unwrap(),
                    _ => Value::decimal(-1_234_567_890_123_456_789_012_345, 5).unwrap(),
                });
            }
            let all = [&d, &t, &ints, &floats, &bools, &bytes, &wide_decs];
            for col in all {
                assert_eq!(group(&[col], &rows), group_values(&[col], &rows));
            }
            // Several key columns: any two, three and all of them, in a random order.
            for _ in 0..6 {
                let count = rng.random_range(2..=all.len());
                let columns: Vec<&Column> = (0..count)
                    .map(|_| all[rng.random_range(0..all.len())])
                    .collect();
                assert_eq!(group(&columns, &rows), group_values(&columns, &rows));
                // A row's slots hash as its values do (a text and a dictionary code alike)
                // and equal exactly the keys that its values equal.
                let key_of =
                    |r: usize| -> Vec<Value> { columns.iter().map(|c| c.get(r)).collect() };
                for &r in rows.iter().take(30) {
                    let key = key_of(r);
                    assert_eq!(slots_hash(&columns, r), key_hash(&key), "{key:?}");
                    for &o in rows.iter().take(30) {
                        let other = key_of(o);
                        let is = columns.iter().zip(&other).all(|(c, v)| slot_is(c, r, v));
                        assert_eq!(is, key == other, "{key:?}");
                        let same = columns.iter().all(|c| slots_same(c, r, c, o));
                        assert_eq!(same, key == other, "{key:?}");
                    }
                }
                // The rows' hashes a column at a time are the hashes row by row, with a
                // dictionary column's from its codes' texts or without.
                let by_row: Vec<u64> = rows.iter().map(|r| slots_hash(&columns, *r)).collect();
                let none = vec![None; columns.len()];
                assert_eq!(rows_hash(&columns, &rows, &none), by_row);
                let texts: Vec<Option<Vec<u64>>> = columns
                    .iter()
                    .map(|c| match c.data() {
                        ColumnVec::Dict(d) if d.extra().is_empty() => {
                            Some(d.dict.iter().map(|s| text_hash(s)).collect())
                        }
                        _ => None,
                    })
                    .collect();
                let of_code: Vec<Option<&[u64]>> = texts.iter().map(|t| t.as_deref()).collect();
                assert_eq!(rows_hash(&columns, &rows, &of_code), by_row);
            }
        }
        // A column of codes alone (no text outside its dictionary), hashed from the codes.
        let mut codes = Column::new(ColumnVec::Dict(Dict::new(dict.clone())), Vec::new());
        for i in [3, 3, 39, 0] {
            codes.push(&Value::text(&format!("s{i:02}")));
        }
        codes.push(&Value::Null);
        let of_code: Vec<u64> = dict.iter().map(|s| text_hash(s)).collect();
        let rows = [4, 0, 2, 1, 3];
        assert_eq!(
            rows_hash(&[&codes], &rows, &[Some(&of_code)]),
            rows.map(|r| key_hash(&[codes.get(r)]))
        );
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

    /// A random orderable column: kind 0 `Int64`, 1 `Float64` (NaN, ±0.0,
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
        // Junk in the NULL slots' payloads (the parts, rebuilt into a checked column).
        let t = col.data_type();
        let (mut data, validity) = col.into_parts();
        for (i, s) in seeds.iter().enumerate() {
            if s.is_none() {
                match &mut data {
                    ColumnVec::Int16(v) => v[i] = 42,
                    ColumnVec::Int32(v) => v[i] = 42,
                    ColumnVec::Int64(v) => v[i] = 42,
                    ColumnVec::Int128(v) => v[i] = 42,
                    ColumnVec::Float32(v) => v[i] = rizzdb_core::F32::new(f32::NAN),
                    ColumnVec::Float64(v) => v[i] = rizzdb_core::F64::new(f64::NAN),
                    ColumnVec::Bool(v) => v[i] = true,
                    ColumnVec::Text(v) => v[i] = Arc::from("junk"),
                    ColumnVec::Dict(d) => d.codes[i] = u32::MAX,
                    ColumnVec::Array(v) => {
                        v[i] = rizzdb_core::ArrayVal::empty(rizzdb_core::ArrayElemType::Text);
                    }
                    ColumnVec::Json(_) | ColumnVec::Bytes(_) => unreachable!("not orderable"),
                }
            }
        }
        Column::typed(t, data, validity)
    }

    proptest::proptest! {
        #![proptest_config(rizzdb_seed::proptest_config())]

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

/// Lanes per group slot of the typed aggregation kernel (row `i` goes to lane `i mod LANES`).
pub const LANES: usize = 8;

/// The most key values a typed group array spans ([`Kernel`]); a batch with a key outside it
/// takes today's path from that row on (the Fx-map fallback was cut, spec note 9).
pub const MAX_SPAN: usize = 65_536;

/// The per-batch typed aggregation kernel's state. It serves `COUNT`, `SUM` and `AVG` over `I64`
/// inputs with no `GROUP BY` or with one `I64` key, for batches without NULLs in the key and the
/// aggregated columns whose every row is selected; every other batch takes the per-row fold, and
/// `Kernel::merge` adds this state to the groups at the end.
///
/// - **Typed slots.** A key's slot is `key − base` in arrays grown to cover the keys seen (at
///   most [`MAX_SPAN`] values; a key that would widen it further stops the kernel for the rest
///   of the batch). Without `GROUP BY` there is one slot and the counts are the batch lengths.
/// - **Lanes.** Each slot has [`LANES`] independent `u64` counts and `i64` sums, so consecutive
///   rows of one group do not chain through one counter.
/// - **No overflow.** A lane add is `checked_add`; one that would overflow moves the lane into
///   the slot's `i128` spill and restarts the lane at the value (a predictable branch, no
///   pre-pass over the batch).
#[derive(Debug)]
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
pub struct Kernel {
    /// Whether the kernel groups by one key (else one slot).
    grouped: bool,
    /// The key of slot 0.
    pub base: i64,
    /// Slots covered (`base .. base + slots`).
    pub slots: usize,
    /// Per slot × lane: rows.
    counts: Vec<u64>,
    /// Per summed aggregate (in `sum_aggs` order), per slot × lane: the `i64` sums.
    sums: Vec<Vec<i64>>,
    /// Per summed aggregate, per slot: what overflowing lanes moved out.
    spill: Vec<Vec<i128>>,
    /// Rows folded since the slots were last re-based (the re-base's amortization).
    since_rebase: u64,
    /// Bytes currently charged to `Aggregator`'s [`crate::meter::Meter`].
    charged_bytes: usize,
}

/// What [`Kernel::fold`] leaves to its caller.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// Every row folded.
    Done,
    /// Rows `from..` go to today's path: their keys span more than [`MAX_SPAN`] values, or a
    /// re-base would not be amortized yet.
    Rest { from: usize },
    /// Rows `from..` (keys `lo..=hi`) need other slots: the caller merges
    /// [`Kernel::take_totals`] into its groups, calls [`Kernel::rebase`] and folds again.
    Rebase { from: usize, lo: i64, hi: i64 },
}

/// One slot's totals ([`Kernel::totals`]): its key, rows, and per summed aggregate the sum.
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
pub struct SlotTotals {
    pub key: i64,
    pub rows: u64,
    pub sums: Vec<i128>,
}

impl Kernel {
    #[inline]
    fn alloc_bytes(slots: usize, summed: usize) -> usize {
        let per_slot = (LANES * std::mem::size_of::<u64>()).saturating_add(summed.saturating_mul(
            (LANES * std::mem::size_of::<i64>()).saturating_add(std::mem::size_of::<i128>()),
        ));
        slots.saturating_mul(per_slot)
    }

    /// Bytes currently charged to the owning `Meter`.
    #[inline]
    #[must_use]
    pub const fn charged_bytes(&self) -> usize {
        self.charged_bytes
    }

    /// A kernel for `summed` aggregates with sums, grouping by one key if `grouped`.
    pub fn new(mem: &crate::meter::Meter<'_>, grouped: bool, summed: usize) -> Self {
        let slots = usize::from(!grouped);
        let bytes = Self::alloc_bytes(slots, summed);
        if bytes > 0 {
            mem.charge(bytes);
        }
        Self {
            grouped,
            base: 0,
            slots,
            counts: vec![0; slots * LANES],
            sums: vec![vec![0; slots * LANES]; summed],
            spill: vec![vec![0; slots]; summed],
            since_rebase: 0,
            charged_bytes: bytes,
        }
    }

    /// The slots' totals, the slots emptied (a re-base's flush; the caller merges them).
    pub fn take_totals(&mut self) -> Vec<SlotTotals> {
        let t = self.totals();
        self.counts.fill(0);
        for s in &mut self.sums {
            s.fill(0);
        }
        for s in &mut self.spill {
            s.fill(0);
        }
        t
    }

    /// New, empty slots for the keys `lo..=hi` (at most [`MAX_SPAN`] values; the slots must
    /// have been taken). Returns `false` without allocating if `mem` refuses the budget.
    pub fn rebase(&mut self, mem: &crate::meter::Meter<'_>, lo: i64, hi: i64) -> bool {
        let slots = usize::try_from(i128::from(hi) - i128::from(lo) + 1).expect("a span");
        assert!(slots <= MAX_SPAN, "a re-base within the span bound");
        debug_assert!(self.counts.iter().all(|c| *c == 0), "slots taken first");
        self.counts = Vec::new();
        for s in &mut self.sums {
            *s = Vec::new();
        }
        for s in &mut self.spill {
            *s = Vec::new();
        }
        mem.release(self.charged_bytes);
        self.charged_bytes = 0;
        self.slots = 0;
        let new_bytes = Self::alloc_bytes(slots, self.sums.len());
        if !mem.try_charge(new_bytes) {
            return false;
        }
        self.base = lo;
        self.slots = slots;
        self.counts = vec![0; slots * LANES];
        for s in &mut self.sums {
            *s = vec![0; slots * LANES];
        }
        for s in &mut self.spill {
            *s = vec![0; slots];
        }
        self.since_rebase = 0;
        self.charged_bytes = new_bytes;
        true
    }

    /// Folds rows `from..len` of a batch: `keys` (the group column's values, when grouped)
    /// and the summed columns' values `inputs` (all of one length, no NULLs). The slots grow
    /// (doubling) to cover new keys up to [`MAX_SPAN`] values. A key beyond decides for the
    /// rest of the batch from its own key range (computed only then): wider than
    /// [`MAX_SPAN`], or a re-base not yet amortized (fewer rows folded since the last one than
    /// the slots), is [`Step::Rest`]; otherwise [`Step::Rebase`] (review of A9, 1).
    pub fn fold(
        &mut self,
        mem: &crate::meter::Meter<'_>,
        keys: Option<&[i64]>,
        inputs: &[&[i64]],
        len: usize,
        from: usize,
    ) -> Step {
        let Some(keys) = keys else {
            debug_assert!(!self.grouped && from == 0);
            self.counts[0] += len as u64;
            for (a, v) in inputs.iter().enumerate() {
                let sums = &mut self.sums[a][..LANES];
                let spill = &mut self.spill[a][0];
                let (chunks, rest) = v.as_chunks::<LANES>();
                for chunk in chunks {
                    for (lane, x) in sums.iter_mut().zip(chunk) {
                        add(lane, *x, spill);
                    }
                }
                for (lane, x) in sums.iter_mut().zip(rest) {
                    add(lane, *x, spill);
                }
            }
            return Step::Done;
        };
        debug_assert!(self.grouped);
        let mut from = from;
        loop {
            let stop = match inputs {
                [v] => grouped_one(
                    keys,
                    v,
                    from,
                    self.base,
                    self.slots,
                    &mut self.counts,
                    &mut self.sums[0],
                    &mut self.spill[0],
                ),
                _ => self.grouped_any(keys, inputs, from),
            };
            self.since_rebase += (stop - from) as u64;
            if stop == len {
                return Step::Done;
            }
            let key = keys[stop];
            // Before growing the dense window by a wide jump on very few rows, check whether
            // the remaining batch already exceeds `MAX_SPAN` or whether the key span is much
            // sparser than the rows available to amortize a multi-megabyte dense array; if so,
            // hand straight to the sparse table.
            let (wide_jump, too_sparse) = if self.slots > 0 {
                let base = i128::from(self.base);
                let top = base + self.slots as i128 - 1;
                let span = top.max(i128::from(key)) - base.min(i128::from(key)) + 1;
                let rows_seen_and_left = self.since_rebase.saturating_add((len - stop) as u64);
                let wide = self.since_rebase < 256
                    && len - stop >= 64
                    && span > 256
                    && span <= MAX_SPAN as i128;
                let sparse = span > 1024 && span > 4 * i128::from(rows_seen_and_left);
                (wide, sparse)
            } else {
                (false, false)
            };
            if too_sparse || (wide_jump && batch_span_within_max(&keys[stop..]).is_none()) {
                return Step::Rest { from: stop };
            }
            if !self.grow(mem, key) {
                if mem.is_refused() || self.since_rebase < self.slots as u64 {
                    return Step::Rest { from: stop };
                }
                return match batch_span_within_max(&keys[stop..]) {
                    Some((lo, hi)) => Step::Rebase { from: stop, lo, hi },
                    None => Step::Rest { from: stop },
                };
            }
            from = stop;
        }
    }

    /// The grouped fold of rows `from..` with any number of summed inputs; returns the first
    /// row whose key lies outside the slots (or the length).
    fn grouped_any(&mut self, keys: &[i64], inputs: &[&[i64]], from: usize) -> usize {
        for (j, &key) in keys[from..].iter().enumerate() {
            let i = from.wrapping_add(j);
            let s = (key as u64).wrapping_sub(self.base as u64);
            if s >= self.slots as u64 {
                return i;
            }
            let s = s as usize;
            let at = s.wrapping_mul(LANES) | (i & (LANES - 1));
            self.counts[at] = self.counts[at].wrapping_add(1);
            for (a, v) in inputs.iter().enumerate() {
                add(&mut self.sums[a][at], v[i], &mut self.spill[a][s]);
            }
        }
        keys.len()
    }

    /// Widens the slots to cover `key` (doubling, at most [`MAX_SPAN`] values); `false` if the
    /// span would exceed it or `mem` refuses the growth budget.
    fn grow(&mut self, mem: &crate::meter::Meter<'_>, key: i64) -> bool {
        let (lo, hi) = if self.slots == 0 {
            (i128::from(key), i128::from(key))
        } else {
            let base = i128::from(self.base);
            let top = base + self.slots as i128 - 1;
            (base.min(i128::from(key)), top.max(i128::from(key)))
        };
        let span = hi - lo + 1;
        if span > MAX_SPAN as i128 {
            return false;
        }
        let want = span.max((2 * self.slots as i128).min(MAX_SPAN as i128));
        // Extend towards the new key: down if it lies below, else up; within `i64`.
        let mut new_lo = if i128::from(key) < i128::from(self.base) || self.slots == 0 {
            hi - want + 1
        } else {
            lo
        };
        new_lo = new_lo.max(i128::from(i64::MIN));
        let new_hi = (new_lo + want - 1).min(i128::from(i64::MAX));
        let new_lo = new_lo.min(lo);
        let slots = usize::try_from(new_hi - new_lo + 1).expect("at most MAX_SPAN");
        let old = self.slots;
        let new_bytes = Self::alloc_bytes(slots, self.sums.len());
        let delta = new_bytes.saturating_sub(self.charged_bytes);
        // Each `Vec` is reallocated one at a time while copying from the old buffer, so transient
        // peak above `new_bytes` is at most one `old * LANES * 8` lane buffer.
        let copy_peak = old.saturating_mul(LANES * std::mem::size_of::<u64>());
        if !mem.try_charge(delta.saturating_add(copy_peak)) {
            return false;
        }
        let shift = if old == 0 {
            0
        } else {
            usize::try_from(i128::from(self.base) - new_lo).expect("the new range covers the old")
        };
        let move_lanes = |v: &mut Vec<i64>| {
            let mut n = vec![0; slots * LANES];
            n[shift * LANES..(shift + old) * LANES].copy_from_slice(&v[..old * LANES]);
            *v = n;
        };
        let mut counts = vec![0; slots * LANES];
        counts[shift * LANES..(shift + old) * LANES].copy_from_slice(&self.counts[..old * LANES]);
        self.counts = counts;
        for s in &mut self.sums {
            move_lanes(s);
        }
        for s in &mut self.spill {
            let mut n = vec![0; slots];
            n[shift..shift + old].copy_from_slice(&s[..old]);
            *s = n;
        }
        mem.release(copy_peak);
        self.charged_bytes = new_bytes;
        self.base = i64::try_from(new_lo).expect("within i64");
        self.slots = slots;
        // Every slot's key is an `i64` (`totals` rebuilds keys as `base + slot`).
        debug_assert!(
            i128::from(self.base) + self.slots as i128 - 1 <= i128::from(i64::MAX),
            "the slots' keys are i64 values"
        );
        true
    }

    /// The slots with rows: their key, rows and exact sums (lanes and spill).
    pub fn totals(&self) -> Vec<SlotTotals> {
        (0..self.slots)
            .filter_map(|s| {
                let lanes = s * LANES..(s + 1) * LANES;
                let rows: u64 = self.counts[lanes.clone()].iter().sum();
                (rows > 0).then(|| SlotTotals {
                    key: self.base.wrapping_add(s as i64),
                    rows,
                    sums: (0..self.sums.len())
                        .map(|a| {
                            self.spill[a][s]
                                + self.sums[a][lanes.clone()]
                                    .iter()
                                    .map(|x| i128::from(*x))
                                    .sum::<i128>()
                        })
                        .collect(),
                })
            })
            .collect()
    }
}

/// Returns `(lo, hi)` of `keys` if its span fits within [`MAX_SPAN`], stopping as soon as the
/// running span exceeds [`MAX_SPAN`].
fn batch_span_within_max(keys: &[i64]) -> Option<(i64, i64)> {
    debug_assert!(!keys.is_empty());
    let mut lo = i64::MAX;
    let mut hi = i64::MIN;
    for &k in keys {
        lo = lo.min(k);
        hi = hi.max(k);
        if i128::from(hi) - i128::from(lo) >= MAX_SPAN as i128 {
            return None;
        }
    }
    Some((lo, hi))
}

/// [`Kernel::grouped_any`] for one summed input (Q2's shape), on borrowed slices. Not
/// inlined: inlined into `Kernel::fold` the loop measured about twice as slow (A9's
/// measurement, note 11).
#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn grouped_one(
    keys: &[i64],
    v: &[i64],
    from: usize,
    base: i64,
    slots: usize,
    counts: &mut [u64],
    sums: &mut [i64],
    spill: &mut [i128],
) -> usize {
    // Sliced, not `skip`ped, and the row index formed only where it is used: these forms
    // measured about twice as fast as `enumerate().skip(from)` (A9's measurement, note 11).
    let (keys, v) = (&keys[from..], &v[from..]);
    for (j, (&key, &x)) in keys.iter().zip(v).enumerate() {
        let s = (key as u64).wrapping_sub(base as u64);
        if s >= slots as u64 {
            return from.wrapping_add(j);
        }
        let at = (s as usize).wrapping_mul(LANES) | (from.wrapping_add(j) & (LANES - 1));
        counts[at] = counts[at].wrapping_add(1);
        let lane = &mut sums[at];
        match lane.checked_add(x) {
            Some(y) => *lane = y,
            None => {
                spill[s as usize] += i128::from(*lane);
                *lane = x;
            }
        }
    }
    from.wrapping_add(keys.len())
}

/// Whether no slot is NULL: a branch-free fold per 64 slots (it vectorizes; an early-exit
/// `all` costs about 0.3 ns a row, a third of the kernel).
pub fn all_valid(validity: &[bool]) -> bool {
    validity
        .chunks(64)
        .all(|c| c.iter().fold(true, |a, &b| a & b))
}

/// `*lane += x`, moving the lane into `spill` first if the add would overflow.
#[inline]
fn add(lane: &mut i64, x: i64, spill: &mut i128) {
    match lane.checked_add(x) {
        Some(y) => *lane = y,
        None => {
            *spill += i128::from(*lane);
            *lane = x;
        }
    }
}
