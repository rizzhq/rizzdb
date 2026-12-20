//! The state of one aggregate call over the rows of a group: `COUNT`, `SUM`, `AVG`, `MIN`,
//! `MAX`, their `DISTINCT` forms and `STRING_AGG` (ADR-0062), one implementation for both
//! engines.

use std::cmp::Ordering;
use std::collections::HashSet;

use rizzdb_core::ast::AggFunc;
use rizzdb_core::ctx::Reservation;
use rizzdb_core::query_memory::value_bytes;
use rizzdb_core::{AvgAcc, DataType, Error, Result, SqlSetKey, Value};

use crate::funcs::MAX_SCALAR_STRING_BYTES;

/// Where an aggregate counts the memory its `DISTINCT` sets and `STRING_AGG` text hold.
pub trait Charge {
    /// Whether [`Charge::charge`] counts against a limit (the caller may skip measuring).
    fn metered(&self) -> bool;

    /// Counts `bytes`.
    ///
    /// # Errors
    ///
    /// The account's refusal.
    fn charge(&mut self, bytes: usize) -> Result<()>;
}

impl Charge for Reservation<'_> {
    fn metered(&self) -> bool {
        self.resources().metered()
    }

    fn charge(&mut self, bytes: usize) -> Result<()> {
        self.grow(bytes)
    }
}

fn invalid(message: impl Into<String>) -> Error {
    Error::InvalidQuery {
        message: message.into(),
    }
}

/// The state of one aggregate call: rows are pushed in, [`AggState::finish`] gives its value.
#[derive(Clone)]
pub struct AggState(Kind);

impl AggState {
    /// The empty state of the standard aggregate `func`.
    #[must_use]
    pub fn new(func: AggFunc) -> Self {
        Self(Kind::new(func))
    }

    /// The empty state of the planned aggregate `agg`.
    #[must_use]
    pub fn for_plan(agg: &rizzdb_sql::PlanAgg) -> Self {
        Self(Kind::for_plan(agg))
    }

    /// Whether `agg` is a `DISTINCT` aggregate (`COUNT/SUM/AVG/STRING_AGG(DISTINCT ...)`).
    #[must_use]
    pub(crate) fn is_distinct_plan(agg: &rizzdb_sql::PlanAgg) -> bool {
        matches!(
            agg,
            rizzdb_sql::PlanAgg::Std(
                AggFunc::CountDistinct | AggFunc::SumDistinct | AggFunc::AvgDistinct,
                _,
                _
            ) | rizzdb_sql::PlanAgg::StringAgg { distinct: true, .. }
        )
    }

    /// The non-distinct equivalent of `agg`, used after external sort-deduplication has already
    /// eliminated duplicate values per group (`ADR-0080`).
    #[must_use]
    pub(crate) fn for_plan_non_distinct(agg: &rizzdb_sql::PlanAgg) -> Self {
        match agg {
            rizzdb_sql::PlanAgg::Std(AggFunc::CountDistinct, _, _) => Self::new(AggFunc::Count),
            rizzdb_sql::PlanAgg::Std(AggFunc::SumDistinct, arg, _) => {
                Self::new(AggFunc::Sum).with_input(arg.as_ref().and_then(|a| a.data_type()))
            }
            rizzdb_sql::PlanAgg::Std(AggFunc::AvgDistinct, arg, _) => {
                Self::new(AggFunc::Avg).with_input(arg.as_ref().and_then(|a| a.data_type()))
            }
            rizzdb_sql::PlanAgg::StringAgg { .. } => Self(Kind::StringAgg {
                distinct: None,
                buf: None,
            }),
            other => Self::for_plan(other),
        }
    }

    /// The aggregate over an argument of static type `ty` (`None`: unknown).
    #[must_use]
    pub fn with_input(self, ty: Option<DataType>) -> Self {
        Self(self.0.with_input(ty))
    }

    /// One row of `COUNT(*)`.
    pub fn push_star(&mut self) {
        self.0.push_star();
    }

    /// One argument value; `NULL` is skipped.
    ///
    /// # Errors
    ///
    /// An overflow, values `MIN`/`MAX` cannot compare, or `mem`'s refusal.
    pub fn push(&mut self, val: Value, mem: &mut dyn Charge) -> Result<()> {
        self.0.push(val, mem)
    }

    /// One `STRING_AGG` value and its delimiter.
    ///
    /// # Errors
    ///
    /// A value without a text form, the result past the string size cap, or `mem`'s refusal.
    pub fn push_string_agg(
        &mut self,
        val: Value,
        delim: Value,
        mem: &mut dyn Charge,
    ) -> Result<()> {
        self.0.push_string_agg(val, delim, mem)
    }

    /// The aggregate's value.
    ///
    /// # Errors
    ///
    /// An integer sum past `int8`, or an average that cannot be represented.
    pub fn finish(self) -> Result<Value> {
        self.0.finish()
    }
}

#[derive(Clone)]
enum Kind {
    Count(i64),
    CountDistinct(HashSet<SqlSetKey>),
    Sum {
        distinct: Option<HashSet<SqlSetKey>>,
        acc: Option<Value>,
        /// Every input so far was `Int64`: the sum is `int8` and may pass `i64` only on the way
        /// (ADR-0058, amended).
        ints: bool,
    },
    Avg {
        distinct: Option<HashSet<SqlSetKey>>,
        acc: AvgAcc,
        /// The argument's static type: a decimal average has the scale `AVG` of it states.
        input: Option<DataType>,
    },
    Extreme {
        is_min: bool,
        best: Option<Value>,
    },
    StringAgg {
        distinct: Option<HashSet<String>>,
        buf: Option<String>,
    },
}

impl Kind {
    /// The empty state of the standard aggregate `func`.
    fn new(func: AggFunc) -> Self {
        match func {
            AggFunc::Count => Self::Count(0),
            AggFunc::CountDistinct => Self::CountDistinct(HashSet::new()),
            AggFunc::Sum => Self::Sum {
                distinct: None,
                acc: None,
                ints: true,
            },
            AggFunc::SumDistinct => Self::Sum {
                distinct: Some(HashSet::new()),
                acc: None,
                ints: true,
            },
            AggFunc::Avg => Self::Avg {
                distinct: None,
                acc: AvgAcc::default(),
                input: None,
            },
            AggFunc::AvgDistinct => Self::Avg {
                distinct: Some(HashSet::new()),
                acc: AvgAcc::default(),
                input: None,
            },
            AggFunc::Min => Self::Extreme {
                is_min: true,
                best: None,
            },
            AggFunc::Max => Self::Extreme {
                is_min: false,
                best: None,
            },
        }
    }

    fn for_plan(agg: &rizzdb_sql::PlanAgg) -> Self {
        match agg {
            rizzdb_sql::PlanAgg::Std(func, arg, _) => {
                Self::new(*func).with_input(arg.as_ref().and_then(|a| a.data_type()))
            }
            rizzdb_sql::PlanAgg::StringAgg { distinct, .. } => Self::StringAgg {
                distinct: distinct.then(HashSet::new),
                buf: None,
            },
        }
    }

    /// The aggregate over an argument of static type `ty` (`None`: unknown).
    fn with_input(mut self, ty: Option<DataType>) -> Self {
        if let Self::Avg { input, .. } = &mut self {
            *input = ty;
        }
        self
    }

    fn push_star(&mut self) {
        if let Self::Count(n) = self {
            *n += 1;
        }
    }

    fn push(&mut self, val: Value, mem: &mut dyn Charge) -> Result<()> {
        if val == Value::Null {
            return Ok(());
        }
        match self {
            Self::Count(n) => {
                *n += 1;
            }
            Self::CountDistinct(set) => {
                let bytes = if mem.metered() {
                    value_bytes(&val) + 16
                } else {
                    0
                };
                if set.insert(SqlSetKey(val)) && bytes > 0 {
                    mem.charge(bytes)?;
                }
            }
            Self::Sum {
                distinct,
                acc,
                ints,
            } => {
                if let Some(set) = distinct {
                    let bytes = if mem.metered() {
                        value_bytes(&val) + 16
                    } else {
                        0
                    };
                    if !set.insert(SqlSetKey(val.clone())) {
                        return Ok(());
                    }
                    if bytes > 0 {
                        mem.charge(bytes)?;
                    }
                }
                *ints &= val.as_i64().is_some();
                *acc = Some(Value::sum_accum(acc.take(), &val)?);
            }
            Self::Avg { distinct, acc, .. } => {
                if let Some(set) = distinct {
                    let bytes = if mem.metered() {
                        value_bytes(&val) + 16
                    } else {
                        0
                    };
                    if !set.insert(SqlSetKey(val.clone())) {
                        return Ok(());
                    }
                    if bytes > 0 {
                        mem.charge(bytes)?;
                    }
                }
                acc.push(&val)?;
            }
            Self::Extreme { is_min, best } => {
                if matches!(val, Value::Json(_)) {
                    return Err(invalid("MIN/MAX is not supported on Json"));
                }
                match best {
                    None => *best = Some(val),
                    Some(cur) => {
                        let ord = val.sql_cmp_mixed(cur)?.ok_or_else(|| {
                            invalid("MIN/MAX expression produced non-comparable values")
                        })?;
                        let replace = if *is_min {
                            ord == Ordering::Less
                        } else {
                            ord == Ordering::Greater
                        };
                        if replace {
                            *cur = val;
                        }
                    }
                }
            }
            Self::StringAgg { .. } => {
                return Err(invalid("STRING_AGG requires value and delimiter arguments"));
            }
        }
        Ok(())
    }

    fn push_string_agg(&mut self, val: Value, delim: Value, mem: &mut dyn Charge) -> Result<()> {
        let Self::StringAgg { distinct, buf } = self else {
            return Err(invalid("push_string_agg called on non-STRING_AGG state"));
        };
        if val == Value::Null {
            return Ok(());
        }
        let s = match val {
            Value::Text(t) => t.to_string(),
            other => other.format_text().ok_or_else(|| {
                invalid(format!(
                    "STRING_AGG cannot convert {:?} to Text",
                    DataType::of_literal(&other)
                ))
            })?,
        };
        let d = match delim {
            Value::Null => None,
            Value::Text(t) => Some(t.to_string()),
            other => Some(other.format_text().ok_or_else(|| {
                invalid(format!(
                    "STRING_AGG delimiter cannot convert {:?} to Text",
                    DataType::of_literal(&other)
                ))
            })?),
        };
        let metered = mem.metered();
        if let Some(set) = distinct {
            if !set.insert(s.clone()) {
                return Ok(());
            }
            if metered {
                mem.charge(s.len() + 40)?;
            }
        }
        match buf {
            None => {
                if s.len() > MAX_SCALAR_STRING_BYTES {
                    return Err(Error::MemoryBudgetExceeded {
                        used: s.len(),
                        budget: MAX_SCALAR_STRING_BYTES,
                    });
                }
                if metered {
                    mem.charge(s.len())?;
                }
                *buf = Some(s);
            }
            Some(out) => {
                let d_len = d.as_deref().map_or(0, str::len);
                let added = d_len.saturating_add(s.len());
                let projected = out.len().saturating_add(added);
                if projected > MAX_SCALAR_STRING_BYTES {
                    return Err(Error::MemoryBudgetExceeded {
                        used: projected,
                        budget: MAX_SCALAR_STRING_BYTES,
                    });
                }
                if metered && added > 0 {
                    mem.charge(added)?;
                }
                if let Some(dl) = d {
                    out.push_str(&dl);
                }
                out.push_str(&s);
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<Value> {
        match self {
            Self::Count(n) => Ok(Value::Int64(n)),
            Self::CountDistinct(set) => {
                Ok(Value::Int64(i64::try_from(set.len()).unwrap_or(i64::MAX)))
            }
            // An integer sum widens only on the way; its result is `int8` or an overflow.
            Self::Sum {
                acc: Some(acc),
                ints: true,
                ..
            } => acc.finish_int_sum(),
            Self::Sum { acc, .. } => Ok(acc.unwrap_or(Value::Null)),
            Self::Avg { acc, input, .. } => acc.finish(input),
            Self::Extreme { best, .. } => Ok(best.unwrap_or(Value::Null)),
            Self::StringAgg { buf, .. } => Ok(buf.map_or(Value::Null, |s| Value::text(&s))),
        }
    }
}
