//! $O(m)$ sliding-window aggregators: invertible add/retract state for `COUNT`/`SUM`/`AVG`
//! and a monotonic deque for `MIN`/`MAX`.

use std::cmp::Ordering;
use std::collections::VecDeque;

use rizzdb_core::ast::AggFunc;
use rizzdb_core::ctx::{Reservation, Resources};
use rizzdb_core::query_memory::value_bytes;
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

    pub(crate) fn reset(&mut self) {
        self.count = 0;
        self.int_sum = 0;
    }

    pub(crate) fn empty_value(&self) -> Value {
        match self.func {
            AggFunc::Count => Value::Int64(0),
            _ => Value::Null,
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

/// Monotonic deque maintaining sliding-window `MIN` or `MAX` in amortized $O(1)$ per row,
/// metering queued values and backing ring capacity against the statement [`Reservation`].
pub(crate) struct MonotonicDeque<'a> {
    is_max: bool,
    soft: bool,
    // mem-bounded: queued values and ring capacity are reserved in `held` before growth
    deque: VecDeque<(usize, Value)>,
    cap_bytes: usize,
    held: Reservation<'a>,
}

impl<'a> MonotonicDeque<'a> {
    pub(crate) fn new(is_max: bool, rc: &'a dyn Resources) -> Self {
        Self {
            is_max,
            soft: false,
            deque: VecDeque::new(),
            cap_bytes: 0,
            held: Reservation::new(rc),
        }
    }

    pub(crate) fn new_soft(is_max: bool, rc: &'a dyn Resources) -> Self {
        Self {
            is_max,
            soft: true,
            deque: VecDeque::new(),
            cap_bytes: 0,
            held: Reservation::new(rc),
        }
    }

    fn slot_bytes() -> usize {
        std::mem::size_of::<(usize, Value)>()
    }

    fn reserve(&mut self, bytes: usize) -> Result<()> {
        if bytes == 0 {
            return Ok(());
        }
        if self.soft {
            if self.held.try_grow(bytes)? {
                Ok(())
            } else {
                Err(Error::MemoryBudgetExceeded {
                    used: self.held.bytes().saturating_add(bytes),
                    budget: self.held.bytes(),
                })
            }
        } else {
            self.held.grow(bytes)
        }
    }

    /// Pushes `(idx, val)` (ignoring `None` / `Value::Null`), popping dominated entries from the
    /// back so the front is always the window extremum.
    pub(crate) fn push(&mut self, idx: usize, val: Option<&Value>) -> Result<()> {
        let Some(v) = val else {
            return Ok(());
        };
        if *v == Value::Null {
            return Ok(());
        }
        while let Some((_, back)) = self.deque.back() {
            let cmp = crate::select::cmp_order(back, v, rizzdb_core::ast::Order::Asc);
            let dominated = if self.is_max {
                cmp != Ordering::Greater
            } else {
                cmp != Ordering::Less
            };
            if dominated {
                if let Some((_, old)) = self.deque.pop_back() {
                    self.held.shrink(value_bytes(&old));
                }
            } else {
                break;
            }
        }
        let val_b = value_bytes(v);
        let next_cap_b = if self.deque.len() >= self.deque.capacity() {
            self.deque
                .capacity()
                .max(4)
                .saturating_mul(2)
                .saturating_mul(Self::slot_bytes())
        } else {
            self.cap_bytes
        };
        let cap_delta = next_cap_b.saturating_sub(self.cap_bytes);
        self.reserve(val_b.saturating_add(cap_delta))?;
        self.cap_bytes = self.cap_bytes.saturating_add(cap_delta);
        self.deque.push_back((idx, v.clone()));
        let actual_cap_b = self.deque.capacity().saturating_mul(Self::slot_bytes());
        if actual_cap_b < self.cap_bytes {
            self.held.shrink(self.cap_bytes - actual_cap_b);
            self.cap_bytes = actual_cap_b;
        } else if actual_cap_b > self.cap_bytes {
            let extra = actual_cap_b - self.cap_bytes;
            self.reserve(extra)?;
            self.cap_bytes = actual_cap_b;
        }
        Ok(())
    }

    /// Evicts any entries with index `< min_idx`.
    pub(crate) fn evict_before(&mut self, min_idx: usize) {
        while self.deque.front().is_some_and(|(idx, _)| *idx < min_idx) {
            if let Some((_, old)) = self.deque.pop_front() {
                self.held.shrink(value_bytes(&old));
            }
        }
        if self.deque.capacity() > 64 && self.deque.len().saturating_mul(4) <= self.deque.capacity()
        {
            self.deque.shrink_to(self.deque.len().max(16));
            let actual_cap_b = self.deque.capacity().saturating_mul(Self::slot_bytes());
            if actual_cap_b < self.cap_bytes {
                self.held.shrink(self.cap_bytes - actual_cap_b);
                self.cap_bytes = actual_cap_b;
            }
        }
    }

    pub(crate) fn current(&self) -> Value {
        self.deque.front().map_or(Value::Null, |(_, v)| v.clone())
    }
}
