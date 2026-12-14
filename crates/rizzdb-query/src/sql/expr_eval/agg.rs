//! Grouped and streaming aggregate expression execution (`ADR-0062`).

use super::super::parser::SelectStmt;
use super::*;
use crate::reader::Reader;
use crate::{AggFunc, ResultSet};
use rizzdb_core::{Error, Result, Value};
use std::cmp::Ordering;
use std::collections::HashSet;

pub(crate) enum ExprAggState {
    Count(i64),
    CountDistinct(HashSet<SqlSetValue>),
    Sum {
        distinct: Option<HashSet<SqlSetValue>>,
        acc: Option<Value>,
        /// Every input so far was `Int64`: the sum is `int8` and may pass `i64` only on the way
        /// (ADR-0058, amended).
        ints: bool,
    },
    Avg {
        distinct: Option<HashSet<SqlSetValue>>,
        acc: rizzdb_core::AvgAcc,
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

impl ExprAggState {
    /// The empty state of the standard aggregate `func`.
    pub(crate) fn new(func: AggFunc) -> Self {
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
                acc: rizzdb_core::AvgAcc::default(),
            },
            AggFunc::AvgDistinct => Self::Avg {
                distinct: Some(HashSet::new()),
                acc: rizzdb_core::AvgAcc::default(),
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

    pub(crate) fn for_plan(agg: &rizzdb_sql::PlanAgg) -> Self {
        match agg {
            rizzdb_sql::PlanAgg::Std(func, _) => Self::new(*func),
            rizzdb_sql::PlanAgg::StringAgg { distinct, .. } => Self::StringAgg {
                distinct: distinct.then(HashSet::new),
                buf: None,
            },
        }
    }

    pub(crate) fn push_star(&mut self) {
        if let Self::Count(n) = self {
            *n += 1;
        }
    }

    pub(crate) fn push(&mut self, val: Value) -> Result<()> {
        if val == Value::Null {
            return Ok(());
        }
        match self {
            Self::Count(n) => {
                *n += 1;
            }
            Self::CountDistinct(set) => {
                let bytes = if crate::budget::metered() {
                    crate::budget::value_bytes(&val) + 16
                } else {
                    0
                };
                if set.insert(SqlSetValue(val)) && bytes > 0 {
                    crate::budget::charge_checked(bytes)?;
                }
            }
            Self::Sum {
                distinct,
                acc,
                ints,
            } => {
                if let Some(set) = distinct {
                    let bytes = if crate::budget::metered() {
                        crate::budget::value_bytes(&val) + 16
                    } else {
                        0
                    };
                    if !set.insert(SqlSetValue(val.clone())) {
                        return Ok(());
                    }
                    if bytes > 0 {
                        crate::budget::charge_checked(bytes)?;
                    }
                }
                *ints &= matches!(val, Value::Int64(_));
                *acc = Some(Value::sum_accum(acc.take(), &val)?);
            }
            Self::Avg { distinct, acc } => {
                if let Some(set) = distinct {
                    let bytes = if crate::budget::metered() {
                        crate::budget::value_bytes(&val) + 16
                    } else {
                        0
                    };
                    if !set.insert(SqlSetValue(val.clone())) {
                        return Ok(());
                    }
                    if bytes > 0 {
                        crate::budget::charge_checked(bytes)?;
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
                        let ord = safe_sql_cmp(&val, cur)?.ok_or_else(|| {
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

    pub(crate) fn push_string_agg(&mut self, val: Value, delim: Value) -> Result<()> {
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
                    value_data_type(&other)
                ))
            })?,
        };
        let d = match delim {
            Value::Null => None,
            Value::Text(t) => Some(t.to_string()),
            other => Some(other.format_text().ok_or_else(|| {
                invalid(format!(
                    "STRING_AGG delimiter cannot convert {:?} to Text",
                    value_data_type(&other)
                ))
            })?),
        };
        let metered = crate::budget::metered();
        if let Some(set) = distinct {
            if !set.insert(s.clone()) {
                return Ok(());
            }
            if metered {
                crate::budget::charge_checked(s.len() + 40)?;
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
                    crate::budget::charge_checked(s.len())?;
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
                    crate::budget::charge_checked(added)?;
                }
                if let Some(dl) = d {
                    out.push_str(&dl);
                }
                out.push_str(&s);
            }
        }
        Ok(())
    }

    pub(crate) fn finish(self) -> Result<Value> {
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
            Self::Avg { acc, .. } => acc.finish(),
            Self::Extreme { best, .. } => Ok(best.unwrap_or(Value::Null)),
            Self::StringAgg { buf, .. } => Ok(buf.map_or(Value::Null, |s| Value::text(&s))),
        }
    }
}

pub(crate) fn exec_agg_with_exprs(
    reader: &impl Reader,
    select: &SelectStmt,
    bound: &rizzdb_sql::BoundSelect,
) -> Result<ResultSet> {
    if let Some(rs) = super::super::vec_agg::exec_aggregate_native(reader, select, bound)? {
        return Ok(rs);
    }
    if let Some(rs) = super::super::vec_agg::exec_aggregate(reader, select, bound)? {
        return Ok(rs);
    }
    super::super::subquery::bound_exec::exec_bound_with(reader, select, bound)
}
