//! Columnar `MIN`/`MAX` (`Extremes`) accumulation kernels.

use super::*;

/// Typed per-group running `MIN` / `MAX` accumulator.
///
/// Avoids per-row `Value` allocation for `I64` (`Int64`, `Decimal`, `Date`, `Timestamp`),
/// `Float64`, and `Bool` columns, and compares strings in place for `Text` and `Dict` columns.
/// Unset `I64` / `F64` slots are initialized to the identity extreme (`i64::MAX` / `i64::MIN`,
/// `F64::new(f64::NAN)` / `F64::new(f64::NEG_INFINITY)` per docs/internals/sql-and-types.md total order) so once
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
    /// `Float64` (canonical `F64` total order, docs/internals/sql-and-types.md).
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
                // docs/internals/sql-and-types.md total order: `-inf` is the smallest `F64` and canonical `NaN` is the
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
    pub(super) fn accumulate_int_whole<T: Copy + Into<i64>>(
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
    pub(super) fn accumulate_int_rows<T: Copy + Into<i64>>(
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
