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

    /// Whether `agg` is a `DISTINCT` aggregate (`COUNT/SUM/AVG/ARRAY_AGG/STRING_AGG(DISTINCT ...)`).
    #[must_use]
    pub(crate) fn is_distinct_plan(agg: &rizzdb_sql::PlanAgg) -> bool {
        matches!(
            agg,
            rizzdb_sql::PlanAgg::Std(
                AggFunc::CountDistinct
                    | AggFunc::SumDistinct
                    | AggFunc::AvgDistinct
                    | AggFunc::ArrayAggDistinct,
                _,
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
            rizzdb_sql::PlanAgg::Std(AggFunc::CountDistinct, _, _, _) => Self::new(AggFunc::Count),
            rizzdb_sql::PlanAgg::Std(AggFunc::SumDistinct, arg, _, _) => {
                Self::new(AggFunc::Sum).with_input(arg.as_ref().and_then(|a| a.data_type()))
            }
            rizzdb_sql::PlanAgg::Std(AggFunc::AvgDistinct, arg, _, _) => {
                Self::new(AggFunc::Avg).with_input(arg.as_ref().and_then(|a| a.data_type()))
            }
            rizzdb_sql::PlanAgg::Std(AggFunc::ArrayAggDistinct, arg, _, order_by) => {
                Self(Kind::ArrayAgg {
                    distinct: None,
                    order: order_by.iter().map(|o| o.order).collect(),
                    items: Vec::new(),
                    elem_is_array: arg
                        .as_ref()
                        .and_then(|a| a.data_type())
                        .is_some_and(DataType::is_array),
                })
            }
            rizzdb_sql::PlanAgg::StringAgg { order_by, .. } => Self(Kind::StringAgg {
                distinct: None,
                buf: None,
                order: order_by.iter().map(|o| o.order).collect(),
                ordered: Vec::new(),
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

    /// One argument value (`NULL` is skipped except for `ARRAY_AGG`).
    ///
    /// # Errors
    ///
    /// An overflow, values `MIN`/`MAX` cannot compare, or `mem`'s refusal.
    pub fn push(&mut self, val: Value, mem: &mut dyn Charge) -> Result<()> {
        self.0.push_ordered(val, Vec::new(), mem)
    }

    /// One argument value together with its intra-aggregate `ORDER BY` key values.
    pub fn push_ordered(
        &mut self,
        val: Value,
        keys: Vec<Value>,
        mem: &mut dyn Charge,
    ) -> Result<()> {
        self.0.push_ordered(val, keys, mem)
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
        self.0.push_string_agg_ordered(val, delim, Vec::new(), mem)
    }

    /// One `STRING_AGG` value, delimiter, and intra-aggregate `ORDER BY` key values.
    pub fn push_string_agg_ordered(
        &mut self,
        val: Value,
        delim: Value,
        keys: Vec<Value>,
        mem: &mut dyn Charge,
    ) -> Result<()> {
        self.0.push_string_agg_ordered(val, delim, keys, mem)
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
    BoolAnd(Option<bool>),
    BoolOr(Option<bool>),
    ArrayAgg {
        distinct: Option<HashSet<SqlSetKey>>,
        order: Vec<rizzdb_core::ast::Order>,
        items: Vec<(Value, Vec<Value>)>,
        elem_is_array: bool,
    },
    StringAgg {
        distinct: Option<HashSet<String>>,
        buf: Option<String>,
        order: Vec<rizzdb_core::ast::Order>,
        ordered: Vec<(String, Option<String>, Vec<Value>)>,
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
            AggFunc::BoolAnd => Self::BoolAnd(None),
            AggFunc::BoolOr => Self::BoolOr(None),
            AggFunc::ArrayAgg => Self::ArrayAgg {
                distinct: None,
                order: Vec::new(),
                items: Vec::new(),
                elem_is_array: false,
            },
            AggFunc::ArrayAggDistinct => Self::ArrayAgg {
                distinct: Some(HashSet::new()),
                order: Vec::new(),
                items: Vec::new(),
                elem_is_array: false,
            },
            AggFunc::StringAgg => Self::StringAgg {
                distinct: None,
                buf: None,
                order: Vec::new(),
                ordered: Vec::new(),
            },
            AggFunc::StringAggDistinct => Self::StringAgg {
                distinct: Some(HashSet::new()),
                buf: None,
                order: Vec::new(),
                ordered: Vec::new(),
            },
        }
    }

    fn for_plan(agg: &rizzdb_sql::PlanAgg) -> Self {
        match agg {
            rizzdb_sql::PlanAgg::Std(func, arg, _, order_by) => {
                let mut state =
                    Self::new(*func).with_input(arg.as_ref().and_then(|a| a.data_type()));
                if let Self::ArrayAgg { order, .. } = &mut state {
                    *order = order_by.iter().map(|o| o.order).collect();
                }
                state
            }
            rizzdb_sql::PlanAgg::StringAgg {
                distinct, order_by, ..
            } => Self::StringAgg {
                distinct: distinct.then(HashSet::new),
                buf: None,
                order: order_by.iter().map(|o| o.order).collect(),
                ordered: Vec::new(),
            },
        }
    }

    /// The aggregate over an argument of static type `ty` (`None`: unknown).
    fn with_input(mut self, ty: Option<DataType>) -> Self {
        match &mut self {
            Self::Avg { input, .. } => *input = ty,
            Self::ArrayAgg { elem_is_array, .. } => {
                *elem_is_array = ty.is_some_and(DataType::is_array);
            }
            _ => {}
        }
        self
    }

    fn push_star(&mut self) {
        if let Self::Count(n) = self {
            *n += 1;
        }
    }

    fn push_ordered(&mut self, val: Value, keys: Vec<Value>, mem: &mut dyn Charge) -> Result<()> {
        if let Self::ArrayAgg {
            distinct, items, ..
        } = self
        {
            let metered = mem.metered();
            if let Some(set) = distinct {
                let bytes = if metered { value_bytes(&val) + 16 } else { 0 };
                if !set.insert(SqlSetKey(val.clone())) {
                    return Ok(());
                }
                if bytes > 0 {
                    mem.charge(bytes)?;
                }
            }
            if metered {
                let mut bytes = value_bytes(&val) + 32;
                for k in &keys {
                    bytes = bytes.saturating_add(value_bytes(k) + 8);
                }
                mem.charge(bytes)?;
            }
            items.push((val, keys));
            return Ok(());
        }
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
            Self::BoolAnd(acc) => {
                let Value::Bool(b) = val else {
                    return Err(invalid("bool_and requires boolean argument"));
                };
                *acc = Some(acc.unwrap_or(true) && b);
            }
            Self::BoolOr(acc) => {
                let Value::Bool(b) = val else {
                    return Err(invalid("bool_or requires boolean argument"));
                };
                *acc = Some(acc.unwrap_or(false) || b);
            }
            Self::ArrayAgg { .. } => unreachable!(),
            Self::StringAgg { .. } => {
                return Err(invalid("STRING_AGG requires value and delimiter arguments"));
            }
        }
        Ok(())
    }

    fn push_string_agg_ordered(
        &mut self,
        val: Value,
        delim: Value,
        keys: Vec<Value>,
        mem: &mut dyn Charge,
    ) -> Result<()> {
        let Self::StringAgg {
            distinct,
            buf,
            order,
            ordered,
        } = self
        else {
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
        if !order.is_empty() {
            if metered {
                let mut bytes = s.len() + d.as_deref().map_or(0, str::len) + 48;
                for k in &keys {
                    bytes = bytes.saturating_add(value_bytes(k) + 8);
                }
                mem.charge(bytes)?;
            }
            ordered.push((s, d, keys));
            return Ok(());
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
            Self::BoolAnd(acc) | Self::BoolOr(acc) => Ok(acc.map_or(Value::Null, Value::Bool)),
            Self::ArrayAgg {
                order,
                mut items,
                elem_is_array,
                ..
            } => {
                if items.is_empty() {
                    return Ok(Value::Null);
                }
                if !order.is_empty() {
                    items.sort_by(|a, b| cmp_order_keys(&a.1, &b.1, &order));
                }
                if elem_is_array {
                    // Multidimensional array_agg(arr): concatenate sub-array literals.
                    let mut out = String::from("{");
                    for (i, (v, _)) in items.into_iter().enumerate() {
                        if i > 0 {
                            out.push(',');
                        }
                        match v {
                            Value::Text(s) => out.push_str(&s),
                            Value::Null => {
                                return Err(invalid(
                                    "cannot accumulate null arrays in multidimensional array_agg",
                                ));
                            }
                            other => out.push_str(&other.pg_text().unwrap_or_default()),
                        }
                        if out.len() > MAX_SCALAR_STRING_BYTES {
                            return Err(Error::MemoryBudgetExceeded {
                                used: out.len(),
                                budget: MAX_SCALAR_STRING_BYTES,
                            });
                        }
                    }
                    out.push('}');
                    // Validate rectangular dimensions.
                    let parsed = rizzdb_core::array::parse_pg_array(&out)?;
                    return Ok(Value::text(&parsed.format_pg_text()));
                }
                let vals: Vec<Value> = items.into_iter().map(|(v, _)| v).collect();
                let formatted = rizzdb_core::array::format_pg_array_1d(&vals);
                if formatted.len() > MAX_SCALAR_STRING_BYTES {
                    return Err(Error::MemoryBudgetExceeded {
                        used: formatted.len(),
                        budget: MAX_SCALAR_STRING_BYTES,
                    });
                }
                Ok(Value::text(&formatted))
            }
            Self::StringAgg {
                buf,
                order,
                mut ordered,
                ..
            } => {
                if !order.is_empty() {
                    if ordered.is_empty() {
                        return Ok(Value::Null);
                    }
                    ordered.sort_by(|a, b| cmp_order_keys(&a.2, &b.2, &order));
                    let mut out = String::new();
                    for (idx, (s, d, _)) in ordered.into_iter().enumerate() {
                        if idx > 0
                            && let Some(dl) = d
                        {
                            out.push_str(&dl);
                        }
                        out.push_str(&s);
                        if out.len() > MAX_SCALAR_STRING_BYTES {
                            return Err(Error::MemoryBudgetExceeded {
                                used: out.len(),
                                budget: MAX_SCALAR_STRING_BYTES,
                            });
                        }
                    }
                    return Ok(Value::text(&out));
                }
                Ok(buf.map_or(Value::Null, |s| Value::text(&s)))
            }
        }
    }
}

fn cmp_order_keys(a: &[Value], b: &[Value], orders: &[rizzdb_core::ast::Order]) -> Ordering {
    for ((x, y), ord) in a.iter().zip(b).zip(orders) {
        let c = match (x, y) {
            (Value::Null, Value::Null) => Ordering::Equal,
            (Value::Null, _) => {
                if ord.nulls_first() {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (_, Value::Null) => {
                if ord.nulls_first() {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            _ => {
                let raw = x.sql_cmp_mixed(y).ok().flatten().unwrap_or(Ordering::Equal);
                if ord.is_desc() { raw.reverse() } else { raw }
            }
        };
        if c != Ordering::Equal {
            return c;
        }
    }
    Ordering::Equal
}
