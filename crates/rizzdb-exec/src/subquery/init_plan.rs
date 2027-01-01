//! Lazy `InitPlan` arena and streaming execution for uncorrelated expression subqueries
//! (`docs/internals/query-execution.md`, `ADR-0080`).
//!
//! Non-volatile uncorrelated scalar, `EXISTS`, `ARRAY`, `IN`, and row-`IN` subqueries are lowered
//! inline to [`TypedExpr::InitPlan`] / [`TypedExpr::InitIn`] / [`TypedExpr::InitRowIn`] slots
//! owned by [`WithInitPlans`]. Each slot stays uninitialized until the first live row actually
//! evaluates the referencing expression (honoring empty inputs, `LEFT`/`RIGHT`/`FULL`/`ANTI`
//! joins, `LIMIT 0`, `HAVING`, `CASE`, `COALESCE`, `AND`, and `OR` short-circuiting without
//! eager execution or probe heuristics).

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use rizzdb_core::ctx::Reservation;
use rizzdb_core::{DataType, Error, Result, ResultBatch, TableId, Value};
use rizzdb_sql::{
    BoundFrom, BoundSelect, ExprType, InValueSet, InitPlanId, RowInValueSet, TypedExpr,
};

use crate::expr::Env;
use crate::storage::Storage;

use super::cte::subquery_of;
use super::{Kind, Statement, Sub, SubEval, SubVal, row_in};

/// Returns `true` iff `e` contains any [`TypedExpr::InitPlan`], [`TypedExpr::InitIn`], or
/// [`TypedExpr::InitRowIn`] node.
pub(crate) fn has_init_plan(e: &TypedExpr) -> bool {
    let mut found = false;
    crate::select::walk(e, |n| {
        found |= matches!(
            n,
            TypedExpr::InitPlan { .. } | TypedExpr::InitIn { .. } | TypedExpr::InitRowIn { .. }
        );
    });
    found
}

/// Planned statement carrying lazily evaluated uncorrelated subquery [`Sub`] slots and an
/// optional spillable `JoinKind::Semi` fallback for top-level uncorrelated `IN` / row-`IN`
/// conjuncts (`soft_in`).
#[derive(Clone, Debug)]
pub(crate) struct WithInitPlans {
    pub(crate) inits: Vec<Sub>,
    pub(crate) body: Box<Statement>,
    pub(crate) semi_fallback: Option<Box<Statement>>,
}

impl WithInitPlans {
    pub(crate) fn calls(&self, names: &[&str]) -> bool {
        self.body.calls(names)
            || self.inits.iter().any(|s| s.plan.calls(names))
            || self
                .semi_fallback
                .as_deref()
                .is_some_and(|fb| fb.calls(names))
    }

    pub(crate) fn number_scans(&mut self, next: &mut usize) {
        self.body.number_scans(next);
        for init in &mut self.inits {
            init.plan.number_scans(next);
        }
        if let Some(fb) = &mut self.semi_fallback {
            fb.number_scans(next);
        }
    }

    pub(crate) fn limit_without_order(&self) -> bool {
        self.body.limit_without_order()
    }

    pub(crate) fn tables(&self) -> Box<dyn Iterator<Item = TableId> + '_> {
        Box::new(
            self.body
                .tables()
                .chain(self.inits.iter().flat_map(|s| s.plan.tables())),
        )
    }

    pub(crate) fn explain(
        &self,
        env: &Env<'_>,
        storage: &dyn Storage,
        names: Option<&[String]>,
        out: &mut crate::explain::Lines,
    ) -> Result<()> {
        self.body.explain(env, storage, names, out)?;
        for (i, init) in self.inits.iter().enumerate() {
            let kind = match init.kind {
                Kind::Scalar(_) => "InitPlan Scalar",
                Kind::Exists(false) => "InitPlan Exists",
                Kind::Exists(true) => "InitPlan NotExists",
                Kind::In(false) | Kind::RowIn(false) => "InitPlan In",
                Kind::In(true) | Kind::RowIn(true) => "InitPlan NotIn",
                Kind::Array => "InitPlan Array",
            };
            out.push(format!("{kind} #{i}"));
            out.nest(|o| init.plan.explain(env, storage, None, o))?;
        }
        Ok(())
    }

    pub(crate) fn for_each(
        &self,
        env: Env<'_>,
        storage: &dyn Storage,
        emit: &mut dyn FnMut(ResultBatch) -> Result<bool>,
    ) -> Result<()> {
        let can_soft_in = self.semi_fallback.is_some() && storage.create_spill_file().is_some();
        if !can_soft_in {
            let arena: Rc<dyn InitPlanLookup + '_> =
                Rc::new(InitPlanArena::new(&self.inits, env.clone(), storage, false));
            let body_env = Env {
                init_plans: Some(arena),
                ..env
            };
            return self.body.for_each(body_env, storage, emit);
        }
        for batch in self.run(env, storage)? {
            if !emit(batch?)? {
                break;
            }
        }
        Ok(())
    }

    pub(crate) fn run<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let can_soft_in = self.semi_fallback.is_some() && storage.create_spill_file().is_some();
        let arena = Rc::new(InitPlanArena::new(
            &self.inits,
            env.clone(),
            storage,
            can_soft_in,
        ));
        let lookup: Rc<dyn InitPlanLookup + 'a> = Rc::clone(&arena) as Rc<dyn InitPlanLookup + 'a>;
        let body_env = Env {
            init_plans: Some(lookup),
            ..env.clone()
        };
        if !can_soft_in {
            return self.body.run(body_env, storage);
        }
        let fallback = self
            .semi_fallback
            .as_deref()
            .expect("checked semi_fallback.is_some()");
        let open_res = {
            let _spec = rizzdb_core::ctx::SpeculativeGuard::new(env.rc);
            self.body.run(body_env, storage)
        };
        match open_res {
            Ok(inner) => Ok(Box::new(WithInitPlansIter {
                state: WithInitPlansState::Speculative {
                    inner,
                    arena,
                    fallback,
                    orig_env: env,
                    storage,
                },
            })),
            Err(Error::MemoryBudgetExceeded { .. }) if arena.spill_in_tripped() => {
                drop(arena);
                fallback.run(env, storage)
            }
            Err(e) => Err(e),
        }
    }
}

enum WithInitPlansState<'a> {
    /// Pulling batches before the first non-empty output batch; `soft_in` fallback is armed.
    Speculative {
        inner: Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>,
        arena: Rc<InitPlanArena<'a>>,
        fallback: &'a Statement,
        orig_env: Env<'a>,
        storage: &'a dyn Storage,
    },
    Streaming(Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>),
    Done,
}

struct WithInitPlansIter<'a> {
    state: WithInitPlansState<'a>,
}

impl Iterator for WithInitPlansIter<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match &mut self.state {
                WithInitPlansState::Done => return None,
                WithInitPlansState::Streaming(iter) => {
                    let item = iter.next();
                    if item.is_none() || matches!(item, Some(Err(_))) {
                        self.state = WithInitPlansState::Done;
                    }
                    return item;
                }
                WithInitPlansState::Speculative {
                    inner,
                    arena,
                    orig_env,
                    ..
                } => {
                    let next = {
                        let _spec = rizzdb_core::ctx::SpeculativeGuard::new(orig_env.rc);
                        inner.next()
                    };
                    match next {
                        Some(Ok(batch)) if batch.is_empty() => continue,
                        Some(Ok(batch)) => {
                            arena.disable_soft_in();
                            let WithInitPlansState::Speculative { inner, .. } =
                                std::mem::replace(&mut self.state, WithInitPlansState::Done)
                            else {
                                unreachable!("checked Speculative state");
                            };
                            self.state = WithInitPlansState::Streaming(inner);
                            return Some(Ok(batch));
                        }
                        None => {
                            self.state = WithInitPlansState::Done;
                            return None;
                        }
                        Some(Err(Error::MemoryBudgetExceeded { .. }))
                            if arena.spill_in_tripped() =>
                        {
                            let WithInitPlansState::Speculative {
                                inner,
                                arena,
                                fallback,
                                orig_env,
                                storage,
                            } = std::mem::replace(&mut self.state, WithInitPlansState::Done)
                            else {
                                unreachable!("checked Speculative state");
                            };
                            drop(inner);
                            drop(arena);
                            match fallback.run(orig_env, storage) {
                                Ok(fb_iter) => {
                                    self.state = WithInitPlansState::Streaming(fb_iter);
                                }
                                Err(e) => return Some(Err(e)),
                            }
                        }
                        Some(Err(e)) => {
                            self.state = WithInitPlansState::Done;
                            return Some(Err(e));
                        }
                    }
                }
            }
        }
    }
}

enum EvaluatedInitPlan {
    Value(Value),
    InSet(Arc<InValueSet>),
    RowInSet(Arc<RowInValueSet>),
}

enum InitSlotState<'a> {
    Uninit,
    Ready {
        value: EvaluatedInitPlan,
        _held: Reservation<'a>,
    },
}

/// Per-execution memoized arena backing [`TypedExpr::InitPlan`], [`TypedExpr::InitIn`], and
/// [`TypedExpr::InitRowIn`] slots (`docs/internals/query-execution.md`, `ADR-0080`).
///
/// Captures the defining query level's `Env` (`params`, `cte_tables`, `scans`, `rc`, and parent
/// `init_plans`) so nested `LateralJoin` / `Apply` parameter rebinding never clobbers an
/// `InitPlan`'s `$1..$n` bindings.
pub(crate) struct InitPlanArena<'a> {
    inits: &'a [Sub],
    slots: Box<[RefCell<InitSlotState<'a>>]>,
    defining_env: Env<'a>,
    storage: &'a dyn Storage,
    soft_in_enabled: Cell<bool>,
    spill_in_tripped: Cell<bool>,
}

impl<'a> InitPlanArena<'a> {
    pub(crate) fn new(
        inits: &'a [Sub],
        defining_env: Env<'a>,
        storage: &'a dyn Storage,
        soft_in_enabled: bool,
    ) -> Self {
        let slots = (0..inits.len())
            .map(|_| RefCell::new(InitSlotState::Uninit))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            inits,
            slots,
            defining_env,
            storage,
            soft_in_enabled: Cell::new(soft_in_enabled),
            spill_in_tripped: Cell::new(false),
        }
    }

    pub(crate) fn disable_soft_in(&self) {
        self.soft_in_enabled.set(false);
    }

    pub(crate) fn spill_in_tripped(&self) -> bool {
        self.spill_in_tripped.get()
    }

    fn ensure_evaluated(&self, id: InitPlanId) -> Result<()> {
        let slot = self.slots.get(id.0).ok_or_else(|| Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("InitPlan slot #{} out of bounds", id.0),
        })?;
        if matches!(&*slot.borrow(), InitSlotState::Ready { .. }) {
            return Ok(());
        }
        let sub = &self.inits[id.0];
        self.defining_env.rc.check_cancel()?;
        let soft_in =
            self.soft_in_enabled.get() && matches!(sub.kind, Kind::In(false) | Kind::RowIn(false));
        let eval_res = {
            let _spec =
                soft_in.then(|| rizzdb_core::ctx::SpeculativeGuard::new(self.defining_env.rc));
            sub.value_inner(self.defining_env.clone(), self.storage, soft_in)
        };
        match eval_res {
            Ok(SubEval::Done(val, held)) => {
                let evaluated = match val {
                    SubVal::Value(v) => EvaluatedInitPlan::Value(v),
                    SubVal::Set(vals) => {
                        let mut set = InValueSet::new_with_seed(
                            (!vals.is_empty()).then_some(sub.column),
                            self.defining_env.rc.hash_seed(),
                        );
                        for v in vals {
                            set.insert(v);
                        }
                        EvaluatedInitPlan::InSet(Arc::new(set))
                    }
                    SubVal::RowSet(set) => EvaluatedInitPlan::RowInSet(set),
                };
                *slot.borrow_mut() = InitSlotState::Ready {
                    value: evaluated,
                    _held: held,
                };
                Ok(())
            }
            Ok(SubEval::SpillIn { held, oom }) => {
                drop(held);
                self.spill_in_tripped.set(true);
                Err(oom.unwrap_or(Error::MemoryBudgetExceeded { used: 0, budget: 0 }))
            }
            Err(e @ Error::MemoryBudgetExceeded { .. }) if soft_in => {
                self.spill_in_tripped.set(true);
                Err(e)
            }
            Err(e) => Err(e),
        }
    }

    pub(crate) fn eval_scalar(&self, id: InitPlanId) -> Result<Value> {
        self.ensure_evaluated(id)?;
        let slot = self.slots[id.0].borrow();
        match &*slot {
            InitSlotState::Ready {
                value: EvaluatedInitPlan::Value(v),
                ..
            } => Ok(v.clone()),
            _ => Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!("InitPlan slot #{} did not produce a scalar value", id.0),
            }),
        }
    }

    pub(crate) fn eval_in(&self, id: InitPlanId, lhs: &Value, negated: bool) -> Result<Value> {
        self.ensure_evaluated(id)?;
        let slot = self.slots[id.0].borrow();
        match &*slot {
            InitSlotState::Ready {
                value: EvaluatedInitPlan::InSet(set),
                ..
            } => set.eval_in_tz(lhs, negated, self.defining_env.rc.time_zone()),
            _ => Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!("InitPlan slot #{} did not produce an IN set", id.0),
            }),
        }
    }

    pub(crate) fn eval_row_in(
        &self,
        id: InitPlanId,
        lhs: &[Value],
        negated: bool,
    ) -> Result<Value> {
        self.ensure_evaluated(id)?;
        let slot = self.slots[id.0].borrow();
        match &*slot {
            InitSlotState::Ready {
                value: EvaluatedInitPlan::RowInSet(set),
                ..
            } => set.eval_in_tz(lhs, negated, self.defining_env.rc.time_zone()),
            _ => Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!("InitPlan slot #{} did not produce a row IN set", id.0),
            }),
        }
    }
}

/// Covariant lookup interface for [`InitPlanArena`] stored in [`Env::init_plans`].
pub(crate) trait InitPlanLookup {
    fn eval_scalar(&self, id: InitPlanId) -> Result<Value>;
    fn eval_in(&self, id: InitPlanId, lhs: &Value, negated: bool) -> Result<Value>;
    fn eval_row_in(&self, id: InitPlanId, lhs: &[Value], negated: bool) -> Result<Value>;
}

impl InitPlanLookup for InitPlanArena<'_> {
    fn eval_scalar(&self, id: InitPlanId) -> Result<Value> {
        InitPlanArena::eval_scalar(self, id)
    }

    fn eval_in(&self, id: InitPlanId, lhs: &Value, negated: bool) -> Result<Value> {
        InitPlanArena::eval_in(self, id, lhs, negated)
    }

    fn eval_row_in(&self, id: InitPlanId, lhs: &[Value], negated: bool) -> Result<Value> {
        InitPlanArena::eval_row_in(self, id, lhs, negated)
    }
}

/// Lowers every uncorrelated expression subquery in `select` into [`TypedExpr::InitPlan`],
/// [`TypedExpr::InitIn`], or [`TypedExpr::InitRowIn`] slots, returning the ordered [`Sub`] plans
/// or `None` if any subquery failed to plan.
pub(crate) fn lower_uncorrelated_to_init_plans(select: &mut BoundSelect) -> Option<Vec<Sub>> {
    let mut state = InitLowerState {
        inits: Vec::new(),
        keys: Vec::new(),
        ok: true,
    };
    if let Some(BoundFrom::TableFunc { args, .. }) = &mut select.from {
        for a in args {
            state.lower_expr(a);
        }
    }
    for j in &mut select.joins {
        if let BoundFrom::TableFunc { args, .. } = &mut j.right {
            for a in args {
                state.lower_expr(a);
            }
        }
        if let Some(on) = &mut j.on {
            state.lower_expr(on);
        }
    }
    if let Some(fl) = &mut select.filter {
        state.lower_expr(fl);
    }
    for g in &mut select.group_by {
        state.lower_expr(g);
    }
    if let Some(h) = &mut select.having {
        state.lower_expr(h);
    }
    for p in &mut select.projections {
        state.lower_expr(&mut p.expr);
    }
    for t in &mut select.distinct_on {
        if let rizzdb_sql::BoundOrderTarget::Expr(e) = t {
            state.lower_expr(e);
        }
    }
    for o in &mut select.order_by {
        if let rizzdb_sql::BoundOrderTarget::Expr(e) = &mut o.target {
            state.lower_expr(e);
        }
    }
    if let Some(l) = &mut select.limit_expr {
        state.lower_expr(l);
    }
    if let Some(o) = &mut select.offset_expr {
        state.lower_expr(o);
    }
    state.ok.then_some(state.inits)
}

struct InitLowerState {
    inits: Vec<Sub>,
    keys: Vec<(Kind, BoundSelect)>,
    ok: bool,
}

impl InitLowerState {
    fn intern(&mut self, kind: Kind, sub_sel: &BoundSelect) -> Option<(InitPlanId, DataType)> {
        if let Some(pos) = self
            .keys
            .iter()
            .position(|(k, q)| *k == kind && q == sub_sel)
        {
            return Some((InitPlanId(pos), self.inits[pos].column));
        }
        let sub = sub_of_kind(kind, sub_sel)?;
        let rhs_type = sub.column;
        let id = InitPlanId(self.inits.len());
        self.inits.push(sub);
        self.keys.push((kind, sub_sel.clone()));
        Some((id, rhs_type))
    }

    // recursion-bounded: TypedExpr height is bounded by parser Limit::TreeDepth / binder DepthBudget
    fn lower_expr(&mut self, e: &mut TypedExpr) {
        if !self.ok {
            return;
        }
        if let TypedExpr::InSubquery {
            expr,
            subquery,
            negated,
        } = e
            && subquery.outer_refs.is_empty()
            && !subquery.is_volatile()
        {
            self.lower_expr(expr);
            if !self.ok {
                return;
            }
            let Some((id, rhs_type)) = self.intern(Kind::In(*negated), subquery) else {
                self.ok = false;
                return;
            };
            let lhs = std::mem::replace(
                expr.as_mut(),
                TypedExpr::Literal(Value::Null, ExprType::Null),
            );
            *e = TypedExpr::InitIn {
                id,
                expr: Box::new(lhs),
                rhs_type,
                negated: *negated,
            };
            return;
        }
        if let TypedExpr::RowInSubquery {
            exprs,
            subquery,
            negated,
        } = e
            && subquery.outer_refs.is_empty()
            && !subquery.is_volatile()
        {
            for ex in exprs.iter_mut() {
                self.lower_expr(ex);
                if !self.ok {
                    return;
                }
            }
            let Some((id, _)) = self.intern(Kind::RowIn(*negated), subquery) else {
                self.ok = false;
                return;
            };
            let lhs = std::mem::take(exprs);
            *e = TypedExpr::InitRowIn {
                id,
                exprs: lhs,
                negated: *negated,
            };
            return;
        }
        let lowered_leaf = match &*e {
            TypedExpr::ScalarSubquery { subquery, ty }
                if subquery.outer_refs.is_empty() && !subquery.is_volatile() =>
            {
                Some((Kind::Scalar(*ty), *ty, subquery.as_ref()))
            }
            TypedExpr::Exists { subquery, negated }
                if subquery.outer_refs.is_empty() && !subquery.is_volatile() =>
            {
                Some((
                    Kind::Exists(*negated),
                    ExprType::Known(DataType::Bool),
                    subquery.as_ref(),
                ))
            }
            TypedExpr::ArraySubquery { subquery, ty }
                if subquery.outer_refs.is_empty() && !subquery.is_volatile() =>
            {
                Some((Kind::Array, ExprType::Known(*ty), subquery.as_ref()))
            }
            _ => None,
        };
        if let Some((kind, out_ty, sub_sel)) = lowered_leaf {
            let Some((id, _)) = self.intern(kind, sub_sel) else {
                self.ok = false;
                return;
            };
            *e = TypedExpr::InitPlan { id, ty: out_ty };
            return;
        }
        if subquery_of(e).is_some() {
            return;
        }
        e.for_each_child_mut(|c| self.lower_expr(c));
    }
}

fn sub_of_kind(kind: Kind, q: &BoundSelect) -> Option<Sub> {
    let columns: Vec<(String, DataType)> = q
        .projections
        .iter()
        .map(|p| (p.name.clone(), p.data_type))
        .collect();
    let column = columns.first().map_or(DataType::Int64, |c| c.1);
    let row_columns: Vec<DataType> = columns.iter().map(|c| c.1).collect();
    Some(Sub {
        kind,
        plan: Box::new(super::plan(q, &columns)?),
        column,
        row_columns,
    })
}

/// Rewrites top-level uncorrelated `WHERE expr IN (SELECT ...)` and row-`IN` conjuncts into
/// spillable `JoinKind::Semi` joins used as the `soft_in` fallback when `InitIn` / `InitRowIn`
/// materialization exceeds `QueryMemoryPool`.
pub(crate) fn try_rewrite_uncorrelated_in_to_semi(
    select: &BoundSelect,
    columns: &[(String, DataType)],
) -> Option<Statement> {
    select.from.as_ref()?;
    let filter = select.filter.as_ref()?;
    // `JoinKind::Semi` does not append columns to the output slot table, so every rewritten
    // semi-join addresses its right-hand side at the same `rhs_slot`.
    let rhs_slot = crate::decorrelate::slot_types(select)?.len();
    let mut parts = Vec::new();
    crate::decorrelate::conjuncts(filter.clone(), &mut parts);
    let single_conjunct = parts.len() == 1;
    let mut out = select.clone();
    let mut kept = Vec::new();
    let mut prior_infallible = true;
    let mut rewrote = false;
    for (idx, part) in parts.into_iter().enumerate() {
        let mut rewritten_join = None;
        if prior_infallible {
            match &part {
                TypedExpr::InSubquery {
                    expr,
                    subquery,
                    negated: false,
                } if subquery.outer_refs.is_empty()
                    && !subquery.is_volatile()
                    && subquery.locking.is_empty()
                    && subquery.output_schema.len() == 1
                    && !expr.is_volatile()
                    && super::split::select_is_pure_infallible(subquery)
                    && !crate::decorrelate::has_subquery(expr)
                    && !crate::decorrelate::escapes(expr, 0) =>
                {
                    let col_dt = subquery.output_schema[0].1;
                    let rhs_col = TypedExpr::Column(rizzdb_sql::ColumnBinding {
                        scope: rizzdb_sql::ScopeId(0),
                        slot: rizzdb_sql::SlotId(rhs_slot),
                        depth: 0,
                        data_type: col_dt,
                    });
                    let on = rizzdb_sql::TypeCoercer::coerce_expr(TypedExpr::Cmp {
                        op: rizzdb_core::ast::CmpOp::Eq,
                        lhs: expr.clone(),
                        rhs: Box::new(rhs_col),
                    });
                    if single_conjunct || super::split::expr_is_pure_infallible(&on) {
                        rewritten_join = Some(rizzdb_sql::BoundJoin {
                            kind: rizzdb_sql::JoinKind::Semi,
                            natural: false,
                            using: Vec::new(),
                            right: BoundFrom::Subquery {
                                query: subquery.clone(),
                                qualifier: format!("\u{0}insemi{idx}"),
                                columns: subquery.output_schema.clone(),
                            },
                            on: Some(on),
                            lateral: false,
                        });
                    }
                }
                TypedExpr::RowInSubquery {
                    exprs,
                    subquery,
                    negated: false,
                } => {
                    rewritten_join = row_in::rewrite_row_in_to_semi(
                        exprs,
                        subquery,
                        rhs_slot,
                        idx,
                        single_conjunct,
                    );
                }
                _ => {}
            }
        }
        if let Some(join) = rewritten_join {
            out.joins.push(join);
            rewrote = true;
        } else {
            prior_infallible &= super::split::expr_is_pure_infallible(&part);
            kept.push(part);
        }
    }
    if !rewrote {
        return None;
    }
    out.filter = rizzdb_sql::combine_typed_conjuncts(kept);
    super::plan(&out, columns)
}
