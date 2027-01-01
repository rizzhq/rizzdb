//! The state of one aggregate call over the rows of a group: `COUNT`, `SUM`, `AVG`, `MIN`,
//! `MAX`, their `DISTINCT` forms and `STRING_AGG` (ADR-0062), one implementation for both
//! engines.

use rizzdb_core::FoldSet;
use std::cmp::Ordering;

use rizzdb_core::ast::AggFunc;
use rizzdb_core::ctx::Reservation;
use rizzdb_core::query_memory::value_bytes;
use rizzdb_core::{AvgAcc, DataType, Error, Result, SqlSetKey, Value};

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

    /// Active session time zone for formatting `TIMESTAMPTZ` values (e.g. `jsonb_agg`).
    fn time_zone(&self) -> &rizzdb_core::types::TimeZone {
        &rizzdb_core::types::TimeZone::UTC
    }

    /// Catalog lookup for user-defined `ENUM` types (`docs/internals/sql-and-types.md`).
    fn enum_def(
        &self,
        _id: rizzdb_core::EnumTypeId,
    ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
        None
    }

    /// Parses a PostgreSQL `{...}` array literal into an [`rizzdb_core::ArrayVal`] while
    /// enforcing cooperative cancellation and memory accounting (`ADR-0105`, `ADR-0113`).
    fn parse_pg_array_val(
        &mut self,
        elem: rizzdb_core::ArrayElemType,
        raw: &str,
    ) -> Result<rizzdb_core::ArrayVal> {
        let tz = self.time_zone().clone();
        let enum_def = match elem {
            rizzdb_core::ArrayElemType::Enum(id) => self.enum_def(id),
            _ => None,
        };
        let metered = self.metered();
        let mut cancel = || Ok(());
        let mut reserve = |bytes: usize| {
            if metered && bytes > 0 {
                self.charge(bytes)?;
            }
            Ok(())
        };
        rizzdb_core::ArrayVal::parse_pg_text_with_hooks(
            elem,
            raw,
            &tz,
            &|_| enum_def.clone(),
            &mut cancel,
            &mut reserve,
        )
    }
}

impl Charge for Reservation<'_> {
    fn metered(&self) -> bool {
        self.resources().metered()
    }

    fn charge(&mut self, bytes: usize) -> Result<()> {
        self.grow(bytes)
    }

    fn time_zone(&self) -> &rizzdb_core::types::TimeZone {
        self.resources().time_zone()
    }

    fn enum_def(
        &self,
        id: rizzdb_core::EnumTypeId,
    ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
        self.resources().enum_def(id)
    }

    fn parse_pg_array_val(
        &mut self,
        elem: rizzdb_core::ArrayElemType,
        raw: &str,
    ) -> Result<rizzdb_core::ArrayVal> {
        let rc = self.resources();
        let mut cancel = || rc.check_cancel();
        let mut reserve = |bytes: usize| self.grow(bytes);
        rizzdb_core::ArrayVal::parse_pg_text_with_hooks(
            elem,
            raw,
            rc.time_zone(),
            &|id| rc.enum_def(id),
            &mut cancel,
            &mut reserve,
        )
    }
}

/// Non-latching [`Charge`] adapter over a [`Reservation`] (`ADR-0080`): routes charges through
/// `try_grow` so budget exhaustion sets `hit = true` and returns `MemoryBudgetExceeded` for
/// spill fallback without latching failure on the underlying `Statement`.
pub struct SoftCharge<'a, 'b> {
    pub(crate) held: &'b mut Reservation<'a>,
    pub(crate) hit: bool,
}

impl<'a, 'b> SoftCharge<'a, 'b> {
    /// Wraps `held` in a soft, non-latching charge adapter.
    pub fn new(held: &'b mut Reservation<'a>) -> Self {
        Self { held, hit: false }
    }

    /// Returns `true` if a charge was refused due to budget exhaustion.
    #[must_use]
    pub fn hit(&self) -> bool {
        self.hit
    }
}

impl Charge for SoftCharge<'_, '_> {
    fn metered(&self) -> bool {
        self.held.resources().metered()
    }

    fn charge(&mut self, bytes: usize) -> Result<()> {
        if bytes == 0 {
            return Ok(());
        }
        if self.held.try_grow(bytes)? {
            Ok(())
        } else {
            self.hit = true;
            Err(Error::MemoryBudgetExceeded {
                used: self.held.bytes().saturating_add(bytes),
                budget: self.held.bytes(),
            })
        }
    }

    fn time_zone(&self) -> &rizzdb_core::types::TimeZone {
        self.held.resources().time_zone()
    }

    fn enum_def(
        &self,
        id: rizzdb_core::EnumTypeId,
    ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
        self.held.resources().enum_def(id)
    }

    fn parse_pg_array_val(
        &mut self,
        elem: rizzdb_core::ArrayElemType,
        raw: &str,
    ) -> Result<rizzdb_core::ArrayVal> {
        let rc = self.held.resources();
        let mut cancel = || rc.check_cancel();
        let mut reserve = |bytes: usize| self.charge(bytes);
        rizzdb_core::ArrayVal::parse_pg_text_with_hooks(
            elem,
            raw,
            rc.time_zone(),
            &|id| rc.enum_def(id),
            &mut cancel,
            &mut reserve,
        )
    }
}

fn invalid(message: impl Into<String>) -> Error {
    Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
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
        Self::new_with_seed(func, (0, 0))
    }

    /// The empty state of the standard aggregate `func` keyed with `seed` (`ADR-0105`).
    #[must_use]
    pub fn new_with_seed(func: AggFunc, seed: (u64, u64)) -> Self {
        Self(Kind::new_with_seed(func, seed))
    }

    /// The empty state of the planned aggregate `agg`.
    #[must_use]
    pub fn for_plan(agg: &rizzdb_sql::PlanAgg) -> Self {
        Self::for_plan_with_seed(agg, (0, 0))
    }

    /// The empty state of the planned aggregate `agg` keyed with `seed` (`ADR-0105`).
    #[must_use]
    pub fn for_plan_with_seed(agg: &rizzdb_sql::PlanAgg, seed: (u64, u64)) -> Self {
        Self(Kind::for_plan_with_seed(agg, seed))
    }

    /// Whether `agg` is a `DISTINCT` aggregate (`COUNT/SUM/AVG/ARRAY_AGG/STRING_AGG/STDDEV/VAR(DISTINCT ...)`).
    #[must_use]
    pub(crate) fn is_distinct_plan(agg: &rizzdb_sql::PlanAgg) -> bool {
        matches!(
            agg,
            rizzdb_sql::PlanAgg::Std(
                AggFunc::CountDistinct
                    | AggFunc::SumDistinct
                    | AggFunc::AvgDistinct
                    | AggFunc::ArrayAggDistinct
                    | AggFunc::JsonbAggDistinct
                    | AggFunc::StddevSampDistinct
                    | AggFunc::StddevPopDistinct
                    | AggFunc::VarSampDistinct
                    | AggFunc::VarPopDistinct,
                _,
                _,
                _
            ) | rizzdb_sql::PlanAgg::StringAgg { distinct: true, .. }
        )
    }

    /// Whether `agg` is an ordered-set aggregate (`PERCENTILE_CONT`/`PERCENTILE_DISC`).
    #[must_use]
    pub(crate) fn is_ordered_set_plan(agg: &rizzdb_sql::PlanAgg) -> bool {
        matches!(agg, rizzdb_sql::PlanAgg::OrderedSet { .. })
    }

    /// Sets the direct fraction argument on an ordered-set aggregate state if not already set.
    pub(crate) fn set_ordered_set_fraction_if_unset(&mut self, frac: Value) {
        if let Kind::OrderedSet(st) = &mut self.0 {
            st.set_fraction_if_unset(frac);
        }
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
            rizzdb_sql::PlanAgg::Std(AggFunc::StddevSampDistinct, _, _, _) => {
                Self::new(AggFunc::StddevSamp)
            }
            rizzdb_sql::PlanAgg::Std(AggFunc::StddevPopDistinct, _, _, _) => {
                Self::new(AggFunc::StddevPop)
            }
            rizzdb_sql::PlanAgg::Std(AggFunc::VarSampDistinct, _, _, _) => {
                Self::new(AggFunc::VarSamp)
            }
            rizzdb_sql::PlanAgg::Std(AggFunc::VarPopDistinct, _, _, _) => {
                Self::new(AggFunc::VarPop)
            }
            rizzdb_sql::PlanAgg::Std(AggFunc::ArrayAggDistinct, arg, _, order_by) => {
                let input_ty = arg.as_ref().and_then(|a| a.data_type());
                let mut st = crate::agg_collect::ArrayAggState::new_with_seed(
                    false,
                    order_by.iter().map(|o| o.order).collect(),
                    (0, 0),
                );
                st.set_input_type(input_ty);
                Self(Kind::ArrayAgg(st))
            }
            rizzdb_sql::PlanAgg::Std(AggFunc::JsonbAggDistinct, _, _, order_by) => {
                Self(Kind::JsonbAgg(crate::agg_json::JsonbAggState::new(
                    false,
                    order_by.iter().map(|o| o.order).collect(),
                )))
            }
            rizzdb_sql::PlanAgg::StringAgg { order_by, .. } => Self(Kind::StringAgg(
                crate::agg_collect::StringAggState::new_with_seed(
                    false,
                    order_by.iter().map(|o| o.order).collect(),
                    (0, 0),
                ),
            )),
            other => Self::for_plan(other),
        }
    }

    /// The aggregate over an argument of static type `ty` (`None`: unknown).
    #[must_use]
    pub fn with_input(self, ty: Option<DataType>) -> Self {
        Self(self.0.with_input(ty))
    }

    /// Configures a `SUM` state to finalize against `out_type` (e.g. widened `Decimal(38, s)`
    /// for Stage-1 pre-aggregation or `Decimal(18, s)` for narrow decimal sums so overflow
    /// consistently returns `NumericOverflow`).
    #[must_use]
    pub(crate) fn with_sum_output(mut self, out_type: Option<DataType>) -> Self {
        if let Kind::Sum {
            out_type: target, ..
        } = &mut self.0
        {
            *target = out_type;
        }
        self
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

    /// Frees dead deduplication sets (`DISTINCT`) and post-sort intra-aggregate `ORDER BY` key
    /// vectors in-place before [`Self::finish`] allocates its final output buffer, returning the
    /// exact previously-charged bytes released so callers can shrink their [`Reservation`]
    /// (`ADR-0080`).
    ///
    /// Idempotent: calling `prepare_finish` more than once returns `0` on subsequent calls, and
    /// [`Self::finish`] preserves the pre-sorted order without re-sorting.
    pub fn prepare_finish(&mut self) -> usize {
        self.0.prepare_finish()
    }

    /// Bytes currently held by `self`'s internal accumulation structures (matching the charges
    /// made by [`Self::push`] / [`Self::push_ordered`] / [`Self::push_string_agg_ordered`]).
    ///
    /// Satisfies `before == self.prepare_finish() + after` across all variants.
    #[must_use]
    pub fn held_bytes(&self) -> usize {
        self.0.held_bytes()
    }

    /// Exact bytes that [`Self::prepare_finish`] will release without mutating `self`.
    #[must_use]
    pub fn pre_finish_free_bytes(&self) -> usize {
        self.0.pre_finish_free_bytes()
    }

    /// Conservative upper bound on the transient bytes [`Self::finish`] will charge to `mem`
    /// while constructing the finalized output value.
    #[must_use]
    pub fn finish_charge_bytes(&self) -> usize {
        self.0.finish_charge_bytes()
    }

    /// The aggregate's value.
    ///
    /// # Errors
    ///
    /// An integer sum past `int8`, an average that cannot be represented, a value past the string
    /// size cap, or `mem`'s refusal.
    pub fn finish(self, mem: &mut dyn Charge) -> Result<Value> {
        self.0.finish(mem)
    }

    /// Snapshots the aggregate's current value without consuming `self` or cloning `DISTINCT`
    /// deduplication hash sets (used by running window frames).
    ///
    /// # Errors
    ///
    /// Same as [`Self::finish`].
    pub fn peek(&self, mem: &mut dyn Charge) -> Result<Value> {
        self.0.peek(mem)
    }
}

#[derive(Clone)]
enum Kind {
    Count(i64),
    CountDistinct(FoldSet<SqlSetKey>),
    Sum {
        distinct: Option<FoldSet<SqlSetKey>>,
        acc: Option<Value>,
        /// Every input so far was `Int64`: the sum is `int8` and may pass `i64` only on the way
        /// (ADR-0058, amended).
        ints: bool,
        /// Optional target output type (`Decimal(38, s)` for widened Stage-1 pre-aggregation or
        /// `Decimal(18, s)` / `Int64` for standard `SUM` finalization).
        out_type: Option<DataType>,
    },
    Avg {
        distinct: Option<FoldSet<SqlSetKey>>,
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
    ArrayAgg(crate::agg_collect::ArrayAggState),
    StringAgg(crate::agg_collect::StringAggState),
    JsonbAgg(crate::agg_json::JsonbAggState),
    JsonbObjectAgg(crate::agg_json::JsonbObjectAggState),
    Stats(crate::agg_stats::StatsAggState),
    OrderedSet(crate::agg_stats::PercentileAggState),
}

impl Kind {
    /// The empty state of the standard aggregate `func`, keyed with `seed`.
    fn new_with_seed(func: AggFunc, seed: (u64, u64)) -> Self {
        use crate::agg_collect::{ArrayAggState, StringAggState};
        use crate::agg_stats::{PercentileAggState, StatsAggState, StatsKind};
        match func {
            AggFunc::Count => Self::Count(0),
            AggFunc::CountDistinct => Self::CountDistinct(FoldSet::with_seed(seed)),
            AggFunc::Sum => Self::Sum {
                distinct: None,
                acc: None,
                ints: true,
                out_type: None,
            },
            AggFunc::SumDistinct => Self::Sum {
                distinct: Some(FoldSet::with_seed(seed)),
                acc: None,
                ints: true,
                out_type: None,
            },
            AggFunc::Avg => Self::Avg {
                distinct: None,
                acc: AvgAcc::default(),
                input: None,
            },
            AggFunc::AvgDistinct => Self::Avg {
                distinct: Some(FoldSet::with_seed(seed)),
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
            AggFunc::ArrayAgg => {
                Self::ArrayAgg(ArrayAggState::new_with_seed(false, Vec::new(), seed))
            }
            AggFunc::ArrayAggDistinct => {
                Self::ArrayAgg(ArrayAggState::new_with_seed(true, Vec::new(), seed))
            }
            AggFunc::StringAgg => {
                Self::StringAgg(StringAggState::new_with_seed(false, Vec::new(), seed))
            }
            AggFunc::StringAggDistinct => {
                Self::StringAgg(StringAggState::new_with_seed(true, Vec::new(), seed))
            }
            AggFunc::JsonbAgg => Self::JsonbAgg(crate::agg_json::JsonbAggState::new_with_seed(
                false,
                Vec::new(),
                seed,
            )),
            AggFunc::JsonbAggDistinct => Self::JsonbAgg(
                crate::agg_json::JsonbAggState::new_with_seed(true, Vec::new(), seed),
            ),
            AggFunc::JsonbObjectAgg => {
                Self::JsonbObjectAgg(crate::agg_json::JsonbObjectAggState::new(Vec::new()))
            }
            AggFunc::StddevSamp => Self::Stats(StatsAggState::new_with_seed(
                StatsKind::StddevSamp,
                false,
                seed,
            )),
            AggFunc::StddevSampDistinct => Self::Stats(StatsAggState::new_with_seed(
                StatsKind::StddevSamp,
                true,
                seed,
            )),
            AggFunc::StddevPop => Self::Stats(StatsAggState::new_with_seed(
                StatsKind::StddevPop,
                false,
                seed,
            )),
            AggFunc::StddevPopDistinct => Self::Stats(StatsAggState::new_with_seed(
                StatsKind::StddevPop,
                true,
                seed,
            )),
            AggFunc::VarSamp => Self::Stats(StatsAggState::new_with_seed(
                StatsKind::VarSamp,
                false,
                seed,
            )),
            AggFunc::VarSampDistinct => {
                Self::Stats(StatsAggState::new_with_seed(StatsKind::VarSamp, true, seed))
            }
            AggFunc::VarPop => {
                Self::Stats(StatsAggState::new_with_seed(StatsKind::VarPop, false, seed))
            }
            AggFunc::VarPopDistinct => {
                Self::Stats(StatsAggState::new_with_seed(StatsKind::VarPop, true, seed))
            }
            AggFunc::PercentileCont => Self::OrderedSet(PercentileAggState::new(
                true,
                rizzdb_core::ast::Order::Asc,
                None,
            )),
            AggFunc::PercentileDisc => Self::OrderedSet(PercentileAggState::new(
                false,
                rizzdb_core::ast::Order::Asc,
                None,
            )),
        }
    }

    fn for_plan_with_seed(agg: &rizzdb_sql::PlanAgg, seed: (u64, u64)) -> Self {
        match agg {
            rizzdb_sql::PlanAgg::Std(func, arg, _, order_by) => {
                let mut state = Self::new_with_seed(*func, seed)
                    .with_input(arg.as_ref().and_then(|a| a.data_type()));
                match &mut state {
                    Self::ArrayAgg(st) => {
                        st.order = order_by.iter().map(|o| o.order).collect();
                    }
                    Self::JsonbAgg(st) => {
                        st.order = order_by.iter().map(|o| o.order).collect();
                    }
                    _ => {}
                }
                state
            }
            rizzdb_sql::PlanAgg::StringAgg {
                distinct, order_by, ..
            } => Self::StringAgg(crate::agg_collect::StringAggState::new_with_seed(
                *distinct,
                order_by.iter().map(|o| o.order).collect(),
                seed,
            )),
            rizzdb_sql::PlanAgg::JsonbObjectAgg { order_by, .. } => {
                Self::JsonbObjectAgg(crate::agg_json::JsonbObjectAggState::new(
                    order_by.iter().map(|o| o.order).collect(),
                ))
            }
            rizzdb_sql::PlanAgg::OrderedSet {
                func,
                order_expr,
                order,
                ..
            } => {
                let continuous = *func == AggFunc::PercentileCont;
                let input_ty = order_expr.data_type();
                let out_elem = if continuous {
                    if input_ty == Some(DataType::Interval) {
                        Some(DataType::Interval)
                    } else {
                        Some(DataType::Float64)
                    }
                } else {
                    input_ty
                };
                Self::OrderedSet(crate::agg_stats::PercentileAggState::new(
                    continuous, *order, out_elem,
                ))
            }
        }
    }

    /// The aggregate over an argument of static type `ty` (`None`: unknown).
    fn with_input(mut self, ty: Option<DataType>) -> Self {
        match &mut self {
            Self::Sum { out_type, .. } if out_type.is_none() => {
                *out_type = ty.and_then(DataType::sum_type);
            }
            Self::Avg { input, .. } => *input = ty,
            Self::ArrayAgg(st) => st.set_input_type(ty),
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
        if let Self::JsonbAgg(st) = self {
            return st.push_ordered(val, keys, mem);
        }
        if let Self::ArrayAgg(st) = self {
            return st.push_ordered(val, keys, mem);
        }
        if val == Value::Null {
            return Ok(());
        }
        match self {
            Self::Count(n) => {
                *n += 1;
            }
            Self::CountDistinct(set) => {
                let key = SqlSetKey(val);
                if set.contains(&key) {
                    return Ok(());
                }
                if mem.metered() {
                    mem.charge(value_bytes(&key.0) + 16)?;
                }
                set.insert(key);
            }
            Self::Sum {
                distinct,
                acc,
                ints,
                ..
            } => {
                if let Some(set) = distinct {
                    let key = SqlSetKey(val.clone());
                    if set.contains(&key) {
                        return Ok(());
                    }
                    if mem.metered() {
                        mem.charge(value_bytes(&val) + 16)?;
                    }
                    let next_acc = Value::sum_accum(acc.clone(), &val)?;
                    set.insert(key);
                    *ints &= val.as_i64().is_some();
                    *acc = Some(next_acc);
                    return Ok(());
                }
                *ints &= val.as_i64().is_some();
                *acc = Some(Value::sum_accum(acc.take(), &val)?);
            }
            Self::Avg { distinct, acc, .. } => {
                if let Some(set) = distinct {
                    let key = SqlSetKey(val.clone());
                    if set.contains(&key) {
                        return Ok(());
                    }
                    if mem.metered() {
                        mem.charge(value_bytes(&val) + 16)?;
                    }
                    acc.push(&val)?;
                    set.insert(key);
                    return Ok(());
                }
                acc.push(&val)?;
            }
            Self::Extreme { is_min, best } => {
                if matches!(val, Value::Json(_)) {
                    return Err(invalid("MIN/MAX is not supported on Json"));
                }
                match best {
                    None => {
                        if mem.metered() {
                            let bytes = val.heap_bytes();
                            if bytes > 0 {
                                mem.charge(bytes)?;
                            }
                        }
                        *best = Some(val);
                    }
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
                            if mem.metered() {
                                let delta = val.heap_bytes().saturating_sub(cur.heap_bytes());
                                if delta > 0 {
                                    mem.charge(delta)?;
                                }
                            }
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
            Self::ArrayAgg(_) | Self::JsonbAgg(_) => unreachable!(),
            Self::StringAgg(_) => {
                return Err(invalid("STRING_AGG requires value and delimiter arguments"));
            }
            Self::Stats(st) => {
                st.push(val, mem)?;
            }
            Self::OrderedSet(_) => {
                return Err(invalid("ordered-set aggregate requires fraction and value"));
            }
            Self::JsonbObjectAgg(_) => {
                return Err(invalid("JSONB_OBJECT_AGG requires key and value arguments"));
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
        match self {
            Self::JsonbObjectAgg(st) => st.push_ordered(val, delim, keys, mem),
            Self::OrderedSet(st) => st.push(val, delim, mem),
            Self::StringAgg(st) => st.push_ordered(val, delim, keys, mem),
            _ => Err(invalid("push_string_agg called on non-STRING_AGG state")),
        }
    }

    fn prepare_finish(&mut self) -> usize {
        match self {
            Self::Count(_) | Self::Extreme { .. } | Self::BoolAnd(_) | Self::BoolOr(_) => 0,
            Self::CountDistinct(set) => {
                let freed: usize = set
                    .iter()
                    .map(|k| value_bytes(&k.0).saturating_add(16))
                    .sum();
                let count = i64::try_from(set.len()).unwrap_or(i64::MAX);
                *self = Self::Count(count);
                freed
            }
            Self::Sum { distinct, .. } | Self::Avg { distinct, .. } => {
                distinct.take().map_or(0, |set| {
                    set.iter()
                        .map(|k| value_bytes(&k.0).saturating_add(16))
                        .sum()
                })
            }
            Self::ArrayAgg(st) => st.prepare_finish(),
            Self::StringAgg(st) => st.prepare_finish(),
            Self::JsonbAgg(st) => st.prepare_finish(),
            Self::JsonbObjectAgg(st) => st.prepare_finish(),
            Self::Stats(st) => st.prepare_finish(),
            Self::OrderedSet(st) => st.prepare_finish(),
        }
    }

    fn pre_finish_free_bytes(&self) -> usize {
        match self {
            Self::Count(_)
            | Self::Extreme { .. }
            | Self::BoolAnd(_)
            | Self::BoolOr(_)
            | Self::OrderedSet(_) => 0,
            Self::CountDistinct(set) => set
                .iter()
                .map(|k| value_bytes(&k.0).saturating_add(16))
                .sum(),
            Self::Sum { distinct, .. } | Self::Avg { distinct, .. } => {
                distinct.as_ref().map_or(0, |set| {
                    set.iter()
                        .map(|k| value_bytes(&k.0).saturating_add(16))
                        .sum()
                })
            }
            Self::ArrayAgg(st) => st.pre_finish_free_bytes(),
            Self::StringAgg(st) => st.pre_finish_free_bytes(),
            Self::JsonbAgg(st) => st.pre_finish_free_bytes(),
            Self::JsonbObjectAgg(st) => st.pre_finish_free_bytes(),
            Self::Stats(st) => st.pre_finish_free_bytes(),
        }
    }

    fn held_bytes(&self) -> usize {
        match self {
            Self::Count(_) | Self::BoolAnd(_) | Self::BoolOr(_) => 0,
            Self::CountDistinct(set) => set
                .iter()
                .map(|k| value_bytes(&k.0).saturating_add(16))
                .sum(),
            Self::Sum { distinct, .. } | Self::Avg { distinct, .. } => {
                distinct.as_ref().map_or(0, |set| {
                    set.iter()
                        .map(|k| value_bytes(&k.0).saturating_add(16))
                        .sum()
                })
            }
            Self::Extreme { best, .. } => best.as_ref().map_or(0, Value::heap_bytes),
            Self::ArrayAgg(st) => st.held_bytes(),
            Self::StringAgg(st) => st.held_bytes(),
            Self::JsonbAgg(st) => st.held_bytes(),
            Self::JsonbObjectAgg(st) => st.held_bytes(),
            Self::Stats(st) => st.held_bytes(),
            Self::OrderedSet(st) => st.held_bytes(),
        }
    }

    fn finish_charge_bytes(&self) -> usize {
        match self {
            Self::Count(_)
            | Self::CountDistinct(_)
            | Self::Sum { .. }
            | Self::Avg { .. }
            | Self::Extreme { .. }
            | Self::BoolAnd(_)
            | Self::BoolOr(_)
            | Self::Stats(_) => 0,
            Self::ArrayAgg(st) => st.finish_charge_bytes(),
            Self::StringAgg(st) => st.finish_charge_bytes(),
            Self::JsonbAgg(st) => st.finish_charge_bytes(),
            Self::JsonbObjectAgg(st) => st.finish_charge_bytes(),
            Self::OrderedSet(st) => st.finish_charge_bytes(),
        }
    }

    fn finish(self, mem: &mut dyn Charge) -> Result<Value> {
        match self {
            Self::Count(n) => Ok(Value::Int64(n)),
            Self::CountDistinct(set) => {
                Ok(Value::Int64(i64::try_from(set.len()).unwrap_or(i64::MAX)))
            }
            Self::Sum {
                acc,
                ints,
                out_type,
                ..
            } => {
                let Some(acc) = acc else {
                    return Ok(Value::Null);
                };
                if let Some(target) = out_type {
                    return target.finish_sum_value(acc);
                }
                if ints {
                    return acc.finish_int_sum();
                }
                Ok(acc)
            }
            Self::Avg { acc, input, .. } => acc.finish(input),
            Self::Extreme { best, .. } => Ok(best.unwrap_or(Value::Null)),
            Self::BoolAnd(acc) | Self::BoolOr(acc) => Ok(acc.map_or(Value::Null, Value::Bool)),
            Self::ArrayAgg(st) => st.finish(mem),
            Self::StringAgg(st) => st.finish(mem),
            Self::JsonbAgg(st) => st.finish(mem),
            Self::JsonbObjectAgg(st) => st.finish(mem),
            Self::Stats(st) => st.finish_value(),
            Self::OrderedSet(st) => st.finish(mem),
        }
    }

    fn peek(&self, mem: &mut dyn Charge) -> Result<Value> {
        match self {
            Self::Count(n) => Ok(Value::Int64(*n)),
            Self::CountDistinct(set) => {
                Ok(Value::Int64(i64::try_from(set.len()).unwrap_or(i64::MAX)))
            }
            Self::Sum {
                acc,
                ints,
                out_type,
                ..
            } => {
                let Some(acc) = acc.clone() else {
                    return Ok(Value::Null);
                };
                if let Some(target) = out_type {
                    return target.finish_sum_value(acc);
                }
                if *ints {
                    return acc.finish_int_sum();
                }
                Ok(acc)
            }
            Self::Avg { acc, input, .. } => acc.clone().finish(*input),
            Self::Extreme { best, .. } => Ok(best.clone().unwrap_or(Value::Null)),
            Self::BoolAnd(acc) | Self::BoolOr(acc) => Ok(acc.map_or(Value::Null, Value::Bool)),
            Self::ArrayAgg(st) => st.peek(mem),
            Self::StringAgg(st) => st.peek(mem),
            Self::JsonbAgg(st) => st.finish_cloned(mem),
            Self::JsonbObjectAgg(st) => st.finish_cloned(mem),
            Self::Stats(st) => st.finish_value(),
            Self::OrderedSet(st) => st.finish_cloned(mem),
        }
    }
}

pub(crate) fn cmp_order_keys(
    a: &[Value],
    b: &[Value],
    orders: &[rizzdb_core::ast::Order],
) -> Ordering {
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

#[cfg(test)]
mod tests {
    use super::*;
    use rizzdb_core::ast::Order;

    struct TrackingCharge {
        used: usize,
        limit: usize,
    }

    impl TrackingCharge {
        fn new(limit: usize) -> Self {
            Self { used: 0, limit }
        }

        fn shrink(&mut self, bytes: usize) {
            self.used = self.used.saturating_sub(bytes);
        }
    }

    impl Charge for TrackingCharge {
        fn metered(&self) -> bool {
            true
        }

        fn charge(&mut self, bytes: usize) -> Result<()> {
            let next = self.used.saturating_add(bytes);
            if next > self.limit {
                return Err(Error::MemoryBudgetExceeded {
                    used: next,
                    budget: self.limit,
                });
            }
            self.used = next;
            Ok(())
        }
    }

    fn string_agg_ordered(distinct: bool, order: Order) -> AggState {
        AggState(Kind::StringAgg(
            crate::agg_collect::StringAggState::new_with_seed(distinct, vec![order], (0, 0)),
        ))
    }

    fn array_agg_ordered(distinct: bool, order: Order) -> AggState {
        let mut st =
            crate::agg_collect::ArrayAggState::new_with_seed(distinct, vec![order], (0, 0));
        st.elem_type = Some(rizzdb_core::ArrayElemType::Text);
        AggState(Kind::ArrayAgg(st))
    }

    #[test]
    fn prepare_finish_accounting_parity_and_idempotence() {
        let mut cases: Vec<(&str, AggState, TrackingCharge)> = vec![
            (
                "count_distinct",
                AggState::new(AggFunc::CountDistinct),
                TrackingCharge::new(usize::MAX),
            ),
            (
                "sum_distinct",
                AggState::new(AggFunc::SumDistinct),
                TrackingCharge::new(usize::MAX),
            ),
            (
                "avg_distinct",
                AggState::new(AggFunc::AvgDistinct),
                TrackingCharge::new(usize::MAX),
            ),
            (
                "array_agg_distinct_ordered",
                array_agg_ordered(true, Order::Asc),
                TrackingCharge::new(usize::MAX),
            ),
            (
                "string_agg_distinct_ordered",
                string_agg_ordered(true, Order::Desc),
                TrackingCharge::new(usize::MAX),
            ),
            (
                "string_agg_distinct_unordered",
                AggState::new(AggFunc::StringAggDistinct),
                TrackingCharge::new(usize::MAX),
            ),
        ];

        for (name, st, mem) in &mut cases {
            match *name {
                "count_distinct" | "sum_distinct" | "avg_distinct" => {
                    for v in [10_i64, 20, 10, 30, 20] {
                        st.push(Value::Int64(v), mem).unwrap();
                    }
                }
                "array_agg_distinct_ordered" => {
                    for (s, k) in [("ccc", 3), ("aaa", 1), ("ccc", 2), ("bbb", 2)] {
                        st.push_ordered(Value::text(s), vec![Value::Int64(k)], mem)
                            .unwrap();
                    }
                }
                "string_agg_distinct_ordered" => {
                    for s in [
                        "alpha-payload",
                        "gamma-payload",
                        "alpha-payload",
                        "beta-payload",
                    ] {
                        let v = Value::text(s);
                        st.push_string_agg_ordered(v.clone(), Value::text("|"), vec![v], mem)
                            .unwrap();
                    }
                }
                "string_agg_distinct_unordered" => {
                    for s in ["x1", "x2", "x1", "x3"] {
                        st.push_string_agg(Value::text(s), Value::text(","), mem)
                            .unwrap();
                    }
                }
                _ => unreachable!(),
            }

            assert_eq!(
                st.held_bytes(),
                mem.used,
                "{name}: held_bytes must match exact accumulated charges"
            );
            let expected_free = st.pre_finish_free_bytes();
            assert!(
                expected_free > 0,
                "{name}: expected non-zero pre_finish_free_bytes"
            );

            let mut baseline_mem = TrackingCharge::new(usize::MAX);
            let expected_val = st.clone().finish(&mut baseline_mem).unwrap();
            let bound = st.finish_charge_bytes();
            assert!(
                bound >= baseline_mem.used,
                "{name}: finish_charge_bytes ({bound}) must bound actual finish charge ({})",
                baseline_mem.used
            );

            let before = st.held_bytes();
            let freed = st.prepare_finish();
            assert_eq!(
                freed, expected_free,
                "{name}: prepare_finish must match estimate"
            );
            assert_eq!(
                before,
                freed + st.held_bytes(),
                "{name}: held_bytes conservation violated"
            );
            assert_eq!(
                st.prepare_finish(),
                0,
                "{name}: prepare_finish must be idempotent"
            );

            let mut finish_mem = TrackingCharge::new(usize::MAX);
            let actual_val = st.clone().finish(&mut finish_mem).unwrap();
            assert_eq!(
                actual_val, expected_val,
                "{name}: finish parity after prepare_finish"
            );
        }
    }

    #[test]
    fn ordered_distinct_string_agg_finishes_within_accumulation_peak_after_prepare_finish() {
        let mut probe = string_agg_ordered(true, Order::Asc);
        let mut unbounded = TrackingCharge::new(usize::MAX);
        let items: Vec<String> = (0..32)
            .map(|i| format!("item-{i:03}-{}", "z".repeat(200)))
            .collect();
        for s in items.iter().rev() {
            let v = Value::text(s);
            probe
                .push_string_agg_ordered(v.clone(), Value::text("|"), vec![v], &mut unbounded)
                .unwrap();
        }
        let peak_accum = unbounded.used;

        // Without prepare_finish(), finishing at `budget == peak_accum` OOMs because `finish()`
        // charges `total_len` while dead `distinct` and `order` key bytes remain reserved.
        let mut no_prep_mem = TrackingCharge::new(peak_accum);
        no_prep_mem.charge(peak_accum).unwrap();
        let err = probe
            .clone()
            .finish(&mut no_prep_mem)
            .expect_err("finish without prepare_finish must exceed exact accumulation peak");
        assert!(matches!(err, Error::MemoryBudgetExceeded { .. }));

        // With prepare_finish() + shrink(freed), the exact same budget succeeds with room to spare.
        let mut prep_mem = TrackingCharge::new(peak_accum);
        prep_mem.charge(peak_accum).unwrap();
        let freed = probe.prepare_finish();
        prep_mem.shrink(freed);
        let val = probe
            .finish(&mut prep_mem)
            .expect("finish after prepare_finish must succeed within accumulation peak");
        let expected = items.join("|");
        assert_eq!(val, Value::text(&expected));
    }

    #[test]
    fn distinct_agg_state_uses_supplied_hash_seed() {
        let mut a = AggState::new_with_seed(AggFunc::CountDistinct, (1, 2));
        let mut b = AggState::new_with_seed(AggFunc::CountDistinct, (3, 4));
        let mut mem_a = TrackingCharge::new(usize::MAX);
        let mut mem_b = TrackingCharge::new(usize::MAX);
        for i in 0..64i64 {
            a.push(Value::Int64(i), &mut mem_a).unwrap();
            b.push(Value::Int64(i), &mut mem_b).unwrap();
        }
        let (Kind::CountDistinct(set_a), Kind::CountDistinct(set_b)) = (&a.0, &b.0) else {
            panic!("expected CountDistinct sets");
        };
        let order_a: Vec<&SqlSetKey> = set_a.iter().collect();
        let order_b: Vec<&SqlSetKey> = set_b.iter().collect();
        assert_eq!(order_a.len(), 64);
        assert_eq!(order_b.len(), 64);
        assert_ne!(
            order_a, order_b,
            "distinct seeds must reorder FoldSet buckets"
        );
        assert_eq!(a.finish(&mut mem_a).unwrap(), Value::Int64(64));
        assert_eq!(b.finish(&mut mem_b).unwrap(), Value::Int64(64));
    }
}
