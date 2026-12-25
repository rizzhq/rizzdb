//! $O(m)$ sliding-window aggregators: invertible add/retract state for `COUNT`/`SUM`/`AVG`
//! and a monotonic deque for `MIN`/`MAX`.

use std::cmp::Ordering;
use std::collections::VecDeque;

use rizzdb_core::ast::AggFunc;
use rizzdb_core::{AvgAcc, DataType, Error, Result, Value};

/// Exact invertible sliding aggregate state supporting $O(1)$ `push`, $O(1)$ `retract`, and
/// $O(1)$ `finish` for `COUNT(*)`, `COUNT(x)`, and integer `SUM(x)` / `AVG(x)`.
///
/// Floating-point and variable-scale `Decimal` sums avoid naive subtraction (which can lose
/// precision on catastrophic cancellation) and fall back to exact per-frame `AggState`.
pub(crate) struct InvertibleAgg {
    func: AggFunc,
    is_star: bool,
    input_ty: Option<DataType>,
    count: i64,
    int_sum: i128,
}

impl InvertibleAgg {
    /// Returns `Some(state)` if `(func, is_star, input_ty)` supports exact $O(1)$ retraction.
    pub(crate) fn try_new(
        func: AggFunc,
        is_star: bool,
        input_ty: Option<DataType>,
    ) -> Option<Self> {
        let supported = match func {
            AggFunc::Count => true,
            AggFunc::Sum | AggFunc::Avg => matches!(
                input_ty,
                Some(DataType::Int16 | DataType::Int32 | DataType::Int64)
            ),
            _ => false,
        };
        if !supported {
            return None;
        }
        Some(Self {
            func,
            is_star,
            input_ty,
            count: 0,
            int_sum: 0,
        })
    }

    pub(crate) fn push(&mut self, val: Option<&Value>) {
        let Some(v) = val else {
            return;
        };
        if self.is_star {
            self.count += 1;
            return;
        }
        if *v == Value::Null {
            return;
        }
        self.count += 1;
        if let Some(n) = v.as_i64() {
            self.int_sum += i128::from(n);
        }
    }

    pub(crate) fn retract(&mut self, val: Option<&Value>) {
        let Some(v) = val else {
            return;
        };
        if self.is_star {
            self.count -= 1;
            return;
        }
        if *v == Value::Null {
            return;
        }
        self.count -= 1;
        if let Some(n) = v.as_i64() {
            self.int_sum -= i128::from(n);
        }
    }

    pub(crate) fn finish(&self) -> Result<Value> {
        match self.func {
            AggFunc::Count => Ok(Value::Int64(self.count)),
            AggFunc::Sum => {
                if self.count == 0 {
                    return Ok(Value::Null);
                }
                i64::try_from(self.int_sum)
                    .map(Value::Int64)
                    .map_err(|_| Error::NumericOverflow)
            }
            AggFunc::Avg => {
                if self.count == 0 {
                    Ok(Value::Null)
                } else {
                    AvgAcc::Int {
                        sum: self.int_sum,
                        count: self.count as u64,
                    }
                    .finish(self.input_ty)
                }
            }
            _ => unreachable!("InvertibleAgg only constructed for Count/Sum/Avg"),
        }
    }
}

/// Monotonic deque maintaining sliding-window `MIN` or `MAX` in amortized $O(1)$ per row.
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
pub(crate) struct MonotonicDeque {
    is_max: bool,
    deque: VecDeque<(usize, Value)>,
}

impl MonotonicDeque {
    pub(crate) fn new(is_max: bool) -> Self {
        Self {
            is_max,
            deque: VecDeque::new(),
        }
    }

    /// Pushes `(idx, val)` (ignoring `None` / `Value::Null`), popping dominated entries from the
    /// back so the front is always the window extremum.
    pub(crate) fn push(&mut self, idx: usize, val: Option<&Value>) {
        let Some(v) = val else {
            return;
        };
        if *v == Value::Null {
            return;
        }
        while let Some((_, back)) = self.deque.back() {
            let cmp = crate::select::cmp_order(back, v, rizzdb_core::ast::Order::Asc);
            let dominated = if self.is_max {
                cmp != Ordering::Greater
            } else {
                cmp != Ordering::Less
            };
            if dominated {
                self.deque.pop_back();
            } else {
                break;
            }
        }
        self.deque.push_back((idx, v.clone()));
    }

    /// Evicts any entries with index `< min_idx`.
    pub(crate) fn evict_before(&mut self, min_idx: usize) {
        while self.deque.front().is_some_and(|(idx, _)| *idx < min_idx) {
            self.deque.pop_front();
        }
    }

    pub(crate) fn current(&self) -> Value {
        self.deque.front().map_or(Value::Null, |(_, v)| v.clone())
    }
}
