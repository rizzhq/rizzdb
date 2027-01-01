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

mod extremes;
mod group;
#[cfg(test)]
mod tests;

pub use extremes::*;
pub use group::*;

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
        ColumnVec::Interval(v) => v[i].cmp(&v[j]),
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
pub(super) fn cmp_typed(col: &Column, op: CmpOp, lit: &Value) -> Option<Vec<Tri>> {
    pub(super) fn map<T>(
        v: &[T],
        valid: &[bool],
        f: impl Fn(&T) -> Ordering,
        op: CmpOp,
    ) -> Vec<Tri> {
        v.iter()
            .zip(valid)
            .map(|(x, ok)| ok.then(|| op.holds(f(x))))
            .collect()
    }
    // An integer or decimal/temporal column compares its physical integers: the binder checked
    // that the literal's type is comparable with the column's (docs/internals/sql-and-types.md: a decimal at the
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
pub(super) fn values(e: &BoundExpr, batch: &Batch, layout: &Layout<'_>) -> Vec<Value> {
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
pub(super) fn in_list(list: &InList, col: &Column) -> Vec<Tri> {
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
pub(super) fn like_typed(col: &Column, pattern: &str, negated: bool) -> Option<Vec<Tri>> {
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
pub(super) fn column_literal<'a>(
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
pub struct Kernel {
    /// Whether the kernel groups by one key (else one slot).
    pub(super) grouped: bool,
    /// The key of slot 0.
    pub base: i64,
    /// Slots covered (`base .. base + slots`).
    pub slots: usize,
    /// Per slot × lane: rows.
    pub(super) counts: Vec<u64>,
    /// Per summed aggregate (in `sum_aggs` order), per slot × lane: the `i64` sums.
    pub(super) sums: Vec<Vec<i64>>,
    /// Per summed aggregate, per slot: what overflowing lanes moved out.
    pub(super) spill: Vec<Vec<i128>>,
    /// Rows folded since the slots were last re-based (the re-base's amortization).
    pub(super) since_rebase: u64,
    /// Bytes currently charged to `Aggregator`'s [`crate::meter::Meter`].
    pub(super) charged_bytes: usize,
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
pub struct SlotTotals {
    pub key: i64,
    pub rows: u64,
    pub sums: Vec<i128>,
}

impl Kernel {
    #[inline]
    pub(super) fn alloc_bytes(slots: usize, summed: usize) -> usize {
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
            // alloc-bounded: pre-charged via mem.charge(Self::alloc_bytes(slots, summed))
            counts: vec![0; slots * LANES],
            // alloc-bounded: pre-charged via mem.charge(Self::alloc_bytes(slots, summed))
            sums: vec![vec![0; slots * LANES]; summed],
            // alloc-bounded: pre-charged via mem.charge(Self::alloc_bytes(slots, summed))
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
        // alloc-bounded: pre-charged via mem.try_charge(new_bytes)
        self.counts = vec![0; slots * LANES];
        for s in &mut self.sums {
            // alloc-bounded: pre-charged via mem.try_charge(new_bytes)
            *s = vec![0; slots * LANES];
        }
        for s in &mut self.spill {
            // alloc-bounded: pre-charged via mem.try_charge(new_bytes)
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
    pub(super) fn grouped_any(&mut self, keys: &[i64], inputs: &[&[i64]], from: usize) -> usize {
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
    pub(super) fn grow(&mut self, mem: &crate::meter::Meter<'_>, key: i64) -> bool {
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
            // alloc-bounded: pre-charged via mem.try_charge(delta + copy_peak)
            let mut n = vec![0; slots * LANES];
            n[shift * LANES..(shift + old) * LANES].copy_from_slice(&v[..old * LANES]);
            *v = n;
        };
        // alloc-bounded: pre-charged via mem.try_charge(delta + copy_peak)
        let mut counts = vec![0; slots * LANES];
        counts[shift * LANES..(shift + old) * LANES].copy_from_slice(&self.counts[..old * LANES]);
        self.counts = counts;
        for s in &mut self.sums {
            move_lanes(s);
        }
        for s in &mut self.spill {
            // alloc-bounded: pre-charged via mem.try_charge(delta + copy_peak)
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
pub(super) fn batch_span_within_max(keys: &[i64]) -> Option<(i64, i64)> {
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
pub(super) fn grouped_one(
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
pub(super) fn add(lane: &mut i64, x: i64, spill: &mut i128) {
    match lane.checked_add(x) {
        Some(y) => *lane = y,
        None => {
            *spill += i128::from(*lane);
            *lane = x;
        }
    }
}
