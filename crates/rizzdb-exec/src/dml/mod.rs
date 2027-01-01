//! `INSERT`, `UPDATE` and `DELETE` as plan nodes over a child plan (ADR-0079): the child
//! plan finds the target rows, the node writes them through a [`Writer`] and projects
//! `RETURNING` over the rows it wrote.

mod insert;
mod joined;

use rizzdb_core::result::ResultSet;
use std::sync::Arc;

use rizzdb_core::{ColumnId, DataType, Error, Result, Row, RowId, TableDef, TableId, Value};
use rizzdb_sql::row_bind::{BoundReturning, BoundRowExpr, ReturningItem};
use rizzdb_sql::{
    BoundAssign, BoundDelete, BoundInsert, BoundInsertSource, BoundMultiAssign, BoundUpdate,
    TypedExpr,
};

use crate::expr::Env;
use crate::storage::{Storage, Writer};
use crate::subquery::{self, CorrelatedMultiSub, RowExprMemos, RowExprPlan, Statement};

/// A planned write.
#[derive(Clone, Debug)]
pub(crate) enum Write {
    Delete(Box<Delete>),
    Update(Box<Update>),
    Insert(Box<Insert>),
}

/// `INSERT`: rows from `VALUES` or a query, completed with defaults and checked.
#[derive(Clone, Debug)]
pub(crate) struct Insert {
    table: TableId,
    def: Arc<TableDef>,
    /// The columns the source fills, in order.
    slots: Vec<ColumnId>,
    /// Identity columns whose `SELECT` source values are replaced with their `DEFAULT`
    /// (`OVERRIDING USER VALUE`).
    overridden_slots: Vec<ColumnId>,
    source: InsertSource,
    /// The default expression of each column that has one.
    defaults: rizzdb_core::FxMap<ColumnId, (String, TypedExpr)>,
    checks: Vec<(Option<String>, RowSlots)>,
    conflict: Option<Conflict>,
    returning: Option<Returning>,
}

/// `ON CONFLICT`: the arbiter that finds a row the new one conflicts with, and the update of
/// that row (`None`: `DO NOTHING`).
#[derive(Clone, Debug)]
struct Conflict {
    arbiter: Arbiter,
    update: Option<ConflictUpdate>,
    /// Whether a foreign key references the table: its actions apply to updated rows.
    referenced: bool,
}

#[derive(Clone, Debug)]
struct Arbiter {
    /// Whether the primary key is included among the conflict arbiters.
    include_pk: bool,
    /// All secondary unique indexes matching the `ON CONFLICT` specification (or all unique
    /// indexes when untargeted).
    indexes: Vec<rizzdb_core::IndexId>,
}

#[derive(Clone, Debug)]
struct ConflictUpdate {
    changed: Vec<ColumnId>,
    assigns: Vec<Assign>,
    filter: Option<RowSlots>,
}

#[derive(Clone, Debug)]
enum InsertSource {
    Values(Vec<Vec<Assign>>),
    Select(Statement),
}

/// A planned multi-column sub-SELECT assignment (`SET (c1, c2) = (SELECT ...)`).
#[derive(Clone, Debug)]
struct MultiAssign {
    columns: Vec<ColumnId>,
    plan: CorrelatedMultiSub,
}

/// `UPDATE`: the rows of `target`, found by their primary key (or trailing `RowId` when joined),
/// get new values of `changed` and `multi_assigns`.
#[derive(Clone, Debug)]
pub(crate) struct Update {
    table: TableId,
    def: Arc<TableDef>,
    target: Statement,
    /// `Some(base)` when `target` outputs a joined row with target live columns at `base..` and
    /// a trailing `Int64` target `RowId`.
    target_slot_base: Option<usize>,
    /// The position of each primary-key column among the target's live columns.
    key: Vec<usize>,
    /// The single-column assigned columns, and the new value of each.
    changed: Vec<ColumnId>,
    assigns: Vec<Assign>,
    /// Multi-column sub-SELECT assignments (`SET (c1, c2) = (SELECT ...)`).
    multi_assigns: Vec<MultiAssign>,
    checks: Vec<(Option<String>, RowSlots)>,
    /// Whether an assigned column is in a foreign key of the table (its new rows are
    /// checked) or one referencing it (its actions apply).
    child_keys: bool,
    parent_keys: bool,
    returning: Option<Returning>,
}

/// The new value of an assigned column.
#[derive(Clone, Debug)]
enum Assign {
    /// The column default: its SQL text and constant expression, or the storage default.
    Default(Option<(String, TypedExpr)>),
    Literal(Value),
    Expr(RowSlots),
    /// An expression over a joined `UPDATE ... FROM` row, reading `inputs` slots.
    JoinedExpr {
        plan: RowExprPlan,
        inputs: Vec<usize>,
    },
}

/// An expression over a stored row (and, in `ON CONFLICT`, the `EXCLUDED` row); its slot `i`
/// reads column `inputs[i].1` of the `EXCLUDED` row when `inputs[i].0`.
#[derive(Clone, Debug)]
struct RowSlots {
    plan: RowExprPlan,
    inputs: Vec<(bool, ColumnId)>,
}

impl RowSlots {
    fn of(e: &BoundRowExpr) -> Option<Self> {
        RowExprPlan::of(&e.expr, e.inputs.len()).map(|plan| Self {
            plan,
            inputs: e.inputs.clone(),
        })
    }

    fn has_subqueries(&self) -> bool {
        self.plan.has_subqueries()
    }

    fn build_input(&self, values: &[Value], excluded: &[Value]) -> Vec<Value> {
        self.inputs
            .iter()
            .map(|&(ex, id)| {
                if ex {
                    &excluded[id.index()]
                } else {
                    &values[id.index()]
                }
                .clone()
            })
            .collect()
    }

    /// Evaluates a subquery-free row expression (e.g. `CHECK` or fast-path `UPDATE`).
    fn eval_pure(&self, values: &[Value], env: &Env<'_>) -> Result<Value> {
        let input = self.build_input(values, &[]);
        self.plan.eval_pure(&input, env)
    }

    /// Evaluates over `values` (and `excluded`), with storage access for any nested subqueries.
    fn eval_with(
        &self,
        values: &[Value],
        excluded: &[Value],
        env: &Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Value> {
        let input = self.build_input(values, excluded);
        self.plan.eval(&input, env, storage)
    }
}

/// `DELETE`: the rows of `target`, found by their primary key (or trailing `RowId` when joined).
#[derive(Clone, Debug)]
pub(crate) struct Delete {
    table: TableId,
    def: Arc<TableDef>,
    /// Whether a foreign key references the table: its actions apply to the deleted rows.
    referenced: bool,
    target: Statement,
    /// `Some(base)` when `target` outputs a joined row with target live columns at `base..` and
    /// a trailing `Int64` target `RowId`.
    target_slot_base: Option<usize>,
    /// The position of each primary-key column among the target's live columns.
    key: Vec<usize>,
    returning: Option<Returning>,
}

/// A `RETURNING` list over a row of the table's live columns.
#[derive(Clone, Debug)]
pub(crate) struct Returning {
    columns: Vec<(String, DataType)>,
    items: Vec<Item>,
}

#[derive(Clone, Debug)]
enum Item {
    /// Every live column.
    Wildcard,
    /// An expression; its slot `i` reads the live column at `inputs[i]`.
    Expr {
        plan: RowExprPlan,
        inputs: Vec<usize>,
    },
}

/// What a write did: the rows it affected, and its `RETURNING` rows.
#[derive(Debug)]
pub struct WriteResult {
    /// The rows inserted, updated or deleted.
    pub affected: usize,
    /// The `RETURNING` output, when the statement has one.
    pub returning: Option<ResultSet>,
    /// With [`crate::PreparedWrite::execute_capturing`], the primary key of each row written
    /// (`None` past 256 rows or for a table without a key): the old-versus-new
    /// differential reads them back.
    #[doc(hidden)]
    pub written_keys: Option<Vec<Vec<Value>>>,
}

/// The most written keys a capturing run records.
const MAX_CAPTURED: usize = 256;

/// The keys of rows written, when a run records them.
struct Capture(Option<Vec<Vec<Value>>>);

impl Capture {
    fn new(on: bool) -> Self {
        Self(on.then(Vec::new))
    }

    fn key(&mut self, key: impl FnOnce() -> Option<Vec<Value>>) {
        if let Some(keys) = &mut self.0 {
            match key() {
                Some(k) if keys.len() < MAX_CAPTURED => keys.push(k),
                _ => self.0 = None,
            }
        }
    }
}

/// Plans the target rows `target` (the live columns), with the positions `key` of the primary
/// key among them. With `key_only` and a primary key, the plan reads only the key: the write
/// reads the rest of a row from storage as it needs it.
/// Plans the target query; with `key_only` it is narrowed in place to the key columns.
fn plan_target(
    target: &mut rizzdb_sql::BoundSelect,
    key: Vec<usize>,
    key_only: bool,
) -> Option<(Statement, Vec<usize>)> {
    if !key_only || key.is_empty() {
        let columns = target.output_schema.clone();
        if subquery::plain(target) {
            return Some((subquery::plan(target, &columns)?, key));
        }
        return Some((
            subquery::plan(&subquery::inline_ctes(target)?, &columns)?,
            key,
        ));
    }
    let mut inlined;
    let narrowed = if subquery::plain(target) {
        target
    } else {
        inlined = subquery::inline_ctes(target)?;
        &mut inlined
    };
    narrowed.projections = key
        .iter()
        .map(|&i| narrowed.projections[i].clone())
        .collect();
    narrowed.output_schema = key
        .iter()
        .map(|&i| narrowed.output_schema[i].clone())
        .collect();
    let columns = narrowed.output_schema.clone();
    let plan = subquery::plan(narrowed, &columns)?;
    Some((plan, (0..key.len()).collect()))
}

/// Plans `d`, or `None` when an expression's shape is not covered.
pub(crate) fn plan_delete(d: &mut BoundDelete, writer: &dyn Writer) -> Option<Write> {
    let live: Vec<_> = d.def.live_columns().map(|(id, _)| id).collect();
    let key = d
        .def
        .primary_key
        .iter()
        .map(|k| live.iter().position(|c| c == k))
        .collect::<Option<Vec<_>>>()?;
    let returning = match &d.returning {
        Some(r) => Some(Returning::of(r, &d.def)?),
        None => None,
    };
    let key_only = d.target_slot_base.is_none() && returning.is_none();
    let (target, key) = plan_target(&mut d.target, key, key_only)?;
    Some(Write::Delete(Box::new(Delete {
        table: d.table,
        def: d.def.clone(),
        referenced: writer.referenced(d.table, None),
        target,
        target_slot_base: d.target_slot_base,
        key,
        returning,
    })))
}

fn plan_multi_assign(ma: &BoundMultiAssign) -> Option<MultiAssign> {
    let plan = CorrelatedMultiSub::plan(&ma.query)?;
    Some(MultiAssign {
        columns: ma.columns.clone(),
        plan,
    })
}

/// Plans `u`, or `None` when an expression's shape is not covered.
pub(crate) fn plan_update(u: &mut BoundUpdate, writer: &dyn Writer) -> Option<Write> {
    let def = &u.def;
    let changed: Vec<ColumnId> = u.assignments.iter().map(|(id, _)| *id).collect();
    let mut all_changed = changed.clone();
    for ma in &u.multi_assignments {
        all_changed.extend_from_slice(&ma.columns);
    }
    let child_keys = def
        .constraints
        .foreign_keys
        .iter()
        .any(|fk| fk.columns.iter().any(|c| all_changed.contains(c)));
    let parent_keys = writer.referenced(u.table, Some(&all_changed));
    let live: Vec<_> = def.live_columns().map(|(id, _)| id).collect();
    let key = def
        .primary_key
        .iter()
        .map(|k| live.iter().position(|c| c == k))
        .collect::<Option<Vec<_>>>()?;
    let assigns = u
        .assignments
        .iter()
        .map(|(_, a)| assign_of(a))
        .collect::<Option<Vec<_>>>()?;
    let multi_assigns = u
        .multi_assignments
        .iter()
        .map(plan_multi_assign)
        .collect::<Option<Vec<_>>>()?;
    let checks = u
        .checks
        .iter()
        .map(|(name, e)| Some((name.clone(), RowSlots::of(e)?)))
        .collect::<Option<Vec<_>>>()?;
    let returning = match &u.returning {
        Some(r) => Some(Returning::of(r, def)?),
        None => None,
    };
    let key_only = u.target_slot_base.is_none() && returning.is_none();
    let (target, key) = plan_target(&mut u.target, key, key_only)?;
    Some(Write::Update(Box::new(Update {
        table: u.table,
        def: def.clone(),
        target,
        target_slot_base: u.target_slot_base,
        key,
        changed,
        assigns,
        multi_assigns,
        checks,
        child_keys,
        parent_keys,
        returning,
    })))
}

/// Plans `i`, or `None` when an expression's shape is not covered.
///
/// # Errors
///
/// `InvalidQuery` for `ON CONFLICT` columns no unique constraint matches.
pub(crate) fn plan_insert(i: &BoundInsert, writer: &dyn Writer) -> Result<Option<Write>> {
    let def = &i.def;

    let conflict = match &i.on_conflict {
        None => None,
        Some(oc) => {
            let arbiter = arbiter(def, oc.target.as_ref(), &writer.unique_indexes(i.table))?;
            let update = match &oc.update {
                None => None,
                Some((assigns, filter)) => {
                    let Some(conv) = assigns.iter().map(|(_, a)| assign_of(a)).collect() else {
                        return Ok(None);
                    };
                    let filter = match filter {
                        None => None,
                        Some(f) => match RowSlots::of(f) {
                            Some(f) => Some(f),
                            None => return Ok(None),
                        },
                    };
                    Some(ConflictUpdate {
                        changed: assigns.iter().map(|(id, _)| *id).collect(),
                        assigns: conv,
                        filter,
                    })
                }
            };
            Some(Conflict {
                arbiter,
                update,
                referenced: writer.referenced(i.table, None),
            })
        }
    };
    Ok(plan_insert_rows(i, conflict))
}

/// Returns `true` iff `a` and `b` represent the same set of index key elements (order-independent,
/// using canonical expression equality; `docs/internals/indexes-and-segments.md`).
fn key_sets_match(a: &[rizzdb_core::IndexKey], b: &[rizzdb_core::IndexKey]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut used = vec![false; b.len()];
    for ka in a {
        let Some(pos) = b
            .iter()
            .enumerate()
            .position(|(j, kb)| !used[j] && rizzdb_sql::implication::index_key_eq(ka, kb))
        else {
            return false;
        };
        used[pos] = true;
    }
    true
}

/// The arbiters of `ON CONFLICT (target) [WHERE pred]`: collects the primary key (if its columns
/// match `target.keys`) and ALL unique indexes whose key set equals `target.keys` and whose
/// partial predicate (if any) is implied by `target.predicate`, or with no target the primary key
/// plus every unique index (matching PostgreSQL `infer_arbiter_indexes`; `docs/internals/indexes-and-segments.md`).
fn arbiter(
    def: &TableDef,
    target: Option<&rizzdb_sql::BoundConflictTarget>,
    unique: &[rizzdb_core::IndexDef],
) -> Result<Arbiter> {
    let Some(target) = target else {
        return Ok(Arbiter {
            include_pk: !def.primary_key.is_empty(),
            indexes: unique.iter().map(|ix| ix.id).collect(),
        });
    };
    let include_pk = if !def.primary_key.is_empty() {
        let pk_keys: Vec<rizzdb_core::IndexKey> = def
            .primary_key
            .iter()
            .copied()
            .map(rizzdb_core::IndexKey::Column)
            .collect();
        key_sets_match(&pk_keys, &target.keys)
    } else {
        false
    };
    let indexes: Vec<rizzdb_core::IndexId> = unique
        .iter()
        .filter(|ix| {
            if def.primary_key_index == Some(ix.id) {
                return false;
            }
            let rizzdb_core::IndexKind::Ordered {
                keys, predicate, ..
            } = &ix.kind
            else {
                return false;
            };
            if !key_sets_match(keys, &target.keys) {
                return false;
            }
            match predicate {
                None => true,
                Some(idx_pred) => target
                    .predicate
                    .as_ref()
                    .is_some_and(|tp| rizzdb_sql::implication::predicate_implies(tp, idx_pred)),
            }
        })
        .map(|ix| ix.id)
        .collect();
    if !include_pk && indexes.is_empty() {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::InvalidColumnReference,
            message:
                "there is no unique or exclusion constraint matching the ON CONFLICT specification"
                    .to_owned(),
        });
    }
    Ok(Arbiter {
        include_pk,
        indexes,
    })
}

fn plan_insert_rows(i: &BoundInsert, conflict: Option<Conflict>) -> Option<Write> {
    let def = &i.def;
    let source = match &i.source {
        BoundInsertSource::Values(rows) => InsertSource::Values(
            rows.iter()
                .map(|r| r.iter().map(assign_of).collect::<Option<Vec<_>>>())
                .collect::<Option<Vec<_>>>()?,
        ),
        BoundInsertSource::Select(sel) => InsertSource::Select(subquery::plan(
            &subquery::inline_ctes(sel)?,
            &sel.output_schema,
        )?),
    };
    let defaults = i
        .defaults
        .iter()
        .map(|(id, sql, e)| {
            crate::select::covered(&e.expr).then(|| (*id, (sql.clone(), e.expr.clone())))
        })
        .collect::<Option<_>>()?;
    let checks = i
        .checks
        .iter()
        .map(|(name, e)| Some((name.clone(), RowSlots::of(e)?)))
        .collect::<Option<Vec<_>>>()?;
    let returning = match &i.returning {
        Some(r) => Some(Returning::of(r, def)?),
        None => None,
    };
    Some(Write::Insert(Box::new(Insert {
        table: i.table,
        def: def.clone(),
        slots: i.slots.clone(),
        overridden_slots: i.overridden_slots.clone(),
        source,
        defaults,
        checks,
        conflict,
        returning,
    })))
}

fn assign_of(a: &BoundAssign) -> Option<Assign> {
    Some(match a {
        BoundAssign::Default(None) => Assign::Default(None),
        BoundAssign::Default(Some((sql, e))) => {
            if !crate::select::covered(&e.expr) {
                return None;
            }
            Assign::Default(Some((sql.clone(), e.expr.clone())))
        }
        BoundAssign::Literal(v) => Assign::Literal(v.clone()),
        BoundAssign::Expr(e) => Assign::Expr(RowSlots::of(e)?),
        BoundAssign::JoinedExpr { expr, inputs } => Assign::JoinedExpr {
            plan: RowExprPlan::of(expr, inputs.len())?,
            inputs: inputs.clone(),
        },
    })
}

impl Returning {
    fn of(r: &BoundReturning, def: &TableDef) -> Option<Self> {
        let live: Vec<_> = def.live_columns().map(|(id, _)| id).collect();
        let mut items = Vec::with_capacity(r.items.len());
        for item in &r.items {
            items.push(match item {
                ReturningItem::Wildcard => Item::Wildcard,
                ReturningItem::Expr(e) => {
                    let plan = RowExprPlan::of(&e.expr, e.inputs.len())?;
                    let inputs = e
                        .inputs
                        .iter()
                        .map(|&(excluded, id)| {
                            (!excluded).then(|| live.iter().position(|c| *c == id))?
                        })
                        .collect::<Option<Vec<_>>>()?;
                    Item::Expr { plan, inputs }
                }
                ReturningItem::JoinedExpr { expr, inputs } => {
                    let plan = RowExprPlan::of(expr, inputs.len())?;
                    Item::Expr {
                        plan,
                        inputs: inputs.clone(),
                    }
                }
            });
        }
        Some(Self {
            columns: r.columns.clone(),
            items,
        })
    }

    /// The `RETURNING` rows of `rows` (each the table's live columns, or joined rows for joined DML).
    fn project(
        &self,
        rows: &[Vec<Value>],
        env: &Env<'_>,
        storage: &dyn Storage,
    ) -> Result<ResultSet> {
        let mut held = rizzdb_core::ctx::Reservation::new(env.rc);
        let expr_plans: Vec<&RowExprPlan> = self
            .items
            .iter()
            .filter_map(|i| match i {
                Item::Wildcard => None,
                Item::Expr { plan, .. } => Some(plan),
            })
            .collect();
        let mut memos = RowExprMemos::new(expr_plans, env.rc.hash_seed());
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            env.rc.check_cancel()?;
            let mut vals = Vec::with_capacity(self.columns.len());
            let mut expr_idx = 0usize;
            for item in &self.items {
                match item {
                    Item::Wildcard => vals.extend(row.iter().cloned()),
                    Item::Expr { plan, inputs } => {
                        let input: Vec<Value> = inputs.iter().map(|&i| row[i].clone()).collect();
                        vals.push(memos.eval(expr_idx, plan, &input, env, storage, &mut held)?);
                        expr_idx += 1;
                    }
                }
            }
            held.grow(
                vals.iter()
                    .map(rizzdb_core::query_memory::value_bytes)
                    .sum(),
            )?;
            out.push(vals);
        }
        Ok(ResultSet::from_rows(self.columns.clone(), out))
    }

    pub(crate) fn columns(&self) -> &[(String, DataType)] {
        &self.columns
    }

    fn has_subqueries(&self) -> bool {
        self.items.iter().any(|i| match i {
            Item::Wildcard => false,
            Item::Expr { plan, .. } => plan.has_subqueries(),
        })
    }

    fn calls(&self, names: &[&str]) -> bool {
        self.items.iter().any(|i| match i {
            Item::Wildcard => false,
            Item::Expr { plan, .. } => plan.calls(names),
        })
    }

    fn number_scans(&mut self, next: &mut usize) {
        for i in &mut self.items {
            if let Item::Expr { plan, .. } = i {
                plan.number_scans(next);
            }
        }
    }

    fn tables(&self) -> Vec<TableId> {
        self.items
            .iter()
            .flat_map(|i| match i {
                Item::Wildcard => Vec::new(),
                Item::Expr { plan, .. } => plan.tables(),
            })
            .collect()
    }
}

fn assign_tables(assigns: &[Assign]) -> Vec<TableId> {
    assigns
        .iter()
        .flat_map(|a| match a {
            Assign::Expr(e) => e.plan.tables(),
            Assign::JoinedExpr { plan, .. } => plan.tables(),
            _ => Vec::new(),
        })
        .collect()
}

fn assign_number_scans(assigns: &mut [Assign], next: &mut usize) {
    for a in assigns {
        match a {
            Assign::Expr(e) => e.plan.number_scans(next),
            Assign::JoinedExpr { plan, .. } => plan.number_scans(next),
            _ => {}
        }
    }
}

impl Write {
    pub(crate) fn returning(&self) -> Option<&Returning> {
        match self {
            Self::Delete(d) => d.returning.as_ref(),
            Self::Update(u) => u.returning.as_ref(),
            Self::Insert(i) => i.returning.as_ref(),
        }
    }

    pub(crate) fn may_trigger_parent_fk(&self) -> bool {
        match self {
            Self::Delete(_) | Self::Update(_) => true,
            Self::Insert(i) => i.conflict.as_ref().is_some_and(|c| c.update.is_some()),
        }
    }

    pub(crate) fn calls(&self, names: &[&str]) -> bool {
        match self {
            Self::Delete(d) => {
                d.target.calls(names) || d.returning.as_ref().is_some_and(|r| r.calls(names))
            }
            Self::Update(u) => {
                u.target.calls(names)
                    || u.returning.as_ref().is_some_and(|r| r.calls(names))
                    || checks_call(&u.checks, names)
                    || u.multi_assigns.iter().any(|ma| ma.plan.calls(names))
                    || u.assigns.iter().any(|a| match a {
                        Assign::Default(d) => d
                            .as_ref()
                            .is_some_and(|(_, e)| crate::select::calls_expr(e, names)),
                        Assign::Literal(_) => false,
                        Assign::Expr(e) => e.plan.calls(names),
                        Assign::JoinedExpr { plan, .. } => plan.calls(names),
                    })
            }
            Self::Insert(i) => {
                i.returning.as_ref().is_some_and(|r| r.calls(names))
                    || checks_call(&i.checks, names)
                    || i.conflict
                        .as_ref()
                        .and_then(|c| c.update.as_ref())
                        .is_some_and(|u| {
                            u.filter.as_ref().is_some_and(|f| f.plan.calls(names))
                                || u.assigns.iter().any(|a| match a {
                                    Assign::Default(d) => d
                                        .as_ref()
                                        .is_some_and(|(_, e)| crate::select::calls_expr(e, names)),
                                    Assign::Literal(_) => false,
                                    Assign::Expr(e) => e.plan.calls(names),
                                    Assign::JoinedExpr { plan, .. } => plan.calls(names),
                                })
                        })
                    || i.defaults
                        .values()
                        .any(|(_, e)| crate::select::calls_expr(e, names))
                    || match &i.source {
                        InsertSource::Select(s) => s.calls(names),
                        InsertSource::Values(rows) => rows.iter().flatten().any(|a| match a {
                            Assign::Expr(e) => e.plan.calls(names),
                            Assign::JoinedExpr { plan, .. } => plan.calls(names),
                            _ => false,
                        }),
                    }
            }
        }
    }

    pub(crate) fn table(&self) -> TableId {
        match self {
            Self::Delete(d) => d.table,
            Self::Update(u) => u.table,
            Self::Insert(i) => i.table,
        }
    }

    /// Numbers the table scans with parameter ranges from `next` on (`Env::scans`).
    pub(crate) fn number_scans(&mut self, next: &mut usize) {
        match self {
            Self::Delete(d) => {
                d.target.number_scans(next);
                if let Some(r) = &mut d.returning {
                    r.number_scans(next);
                }
            }
            Self::Update(u) => {
                u.target.number_scans(next);
                assign_number_scans(&mut u.assigns, next);
                for ma in &mut u.multi_assigns {
                    ma.plan.number_scans(next);
                }
                if let Some(r) = &mut u.returning {
                    r.number_scans(next);
                }
            }
            Self::Insert(i) => {
                match &mut i.source {
                    InsertSource::Select(s) => s.number_scans(next),
                    InsertSource::Values(rows) => {
                        for row in rows {
                            assign_number_scans(row, next);
                        }
                    }
                }
                if let Some(c) = &mut i.conflict
                    && let Some(u) = &mut c.update
                {
                    assign_number_scans(&mut u.assigns, next);
                    if let Some(f) = &mut u.filter {
                        f.plan.number_scans(next);
                    }
                }
                if let Some(r) = &mut i.returning {
                    r.number_scans(next);
                }
            }
        }
    }

    pub(crate) fn tables(&self) -> Box<dyn Iterator<Item = TableId> + '_> {
        let mut extra = self.returning().map(Returning::tables).unwrap_or_default();
        match self {
            Self::Delete(d) => Box::new(
                std::iter::once(d.table)
                    .chain(d.target.tables())
                    .chain(extra),
            ),
            Self::Update(u) => {
                extra.extend(assign_tables(&u.assigns));
                for ma in &u.multi_assigns {
                    extra.extend(ma.plan.tables());
                }
                Box::new(
                    std::iter::once(u.table)
                        .chain(u.target.tables())
                        .chain(extra),
                )
            }
            Self::Insert(i) => {
                if let Some(c) = &i.conflict
                    && let Some(u) = &c.update
                {
                    extra.extend(assign_tables(&u.assigns));
                    if let Some(f) = &u.filter {
                        extra.extend(f.plan.tables());
                    }
                }
                match &i.source {
                    InsertSource::Select(s) => {
                        Box::new(std::iter::once(i.table).chain(s.tables()).chain(extra))
                    }
                    InsertSource::Values(rows) => {
                        for row in rows {
                            extra.extend(assign_tables(row));
                        }
                        Box::new(std::iter::once(i.table).chain(extra))
                    }
                }
            }
        }
    }

    pub(crate) fn run(
        &self,
        env: Env<'_>,
        writer: &mut dyn Writer,
        capture: bool,
    ) -> Result<WriteResult> {
        let mut cap = Capture::new(capture);
        let mut res = match self {
            Self::Delete(d) => d.run(env, writer, &mut cap),
            Self::Update(u) => u.run(env, writer, &mut cap),
            Self::Insert(i) => i.run(env, writer, &mut cap),
        }?;
        res.written_keys = cap.0;
        Ok(res)
    }
}

impl Delete {
    fn run(&self, env: Env<'_>, writer: &mut dyn Writer, cap: &mut Capture) -> Result<WriteResult> {
        if let Some(target_base) = self.target_slot_base {
            return joined::run_joined_delete(self, target_base, env, writer, cap);
        }
        let (rows, ids, mut _held) =
            targets(&self.target, &self.key, &self.def, env.clone(), &*writer)?;
        for row in &rows {
            cap.key(|| {
                (!self.key.is_empty()).then(|| self.key.iter().map(|&i| row[i].clone()).collect())
            });
        }
        // The deleted rows whole, for the actions of the keys referencing them.
        let deleted = if self.referenced {
            let mut rows = Vec::with_capacity(ids.len());
            for id in &ids {
                env.rc.check_cancel()?;
                if let Some(row) = writer.row(self.table, *id)? {
                    _held.grow(
                        row.values()
                            .iter()
                            .map(rizzdb_core::query_memory::value_bytes)
                            .sum(),
                    )?;
                    rows.push(row);
                }
            }
            rows
        } else {
            Vec::new()
        };
        let returning_has_sub = self
            .returning
            .as_ref()
            .is_some_and(Returning::has_subqueries);
        let pre_returning = if returning_has_sub {
            self.returning
                .as_ref()
                .map(|r| r.project(&rows, &env, &*writer))
                .transpose()?
        } else {
            None
        };
        let affected = if ids.is_empty() {
            0
        } else {
            writer.delete_rows(self.table, &ids)?
        };
        writer.parent_deleted(&self.def, &deleted, env.catalog_funcs, env.rc)?;
        let returning = if returning_has_sub {
            pre_returning
        } else {
            self.returning
                .as_ref()
                .map(|r| r.project(&rows, &env, &*writer))
                .transpose()?
        };
        Ok(WriteResult {
            affected,
            returning,
            written_keys: None,
        })
    }
}

impl Update {
    fn run(&self, env: Env<'_>, writer: &mut dyn Writer, cap: &mut Capture) -> Result<WriteResult> {
        if self.target_slot_base.is_some() || !self.multi_assigns.is_empty() {
            return joined::run_joined_or_multi_update(self, env, writer, cap);
        }
        let def = &*self.def;
        let assigns_have_sub = self.assigns.iter().any(|a| match a {
            Assign::Expr(e) => e.has_subqueries(),
            _ => false,
        });
        let returning_has_sub = self
            .returning
            .as_ref()
            .is_some_and(Returning::has_subqueries);
        let row_level = self.child_keys
            || self.parent_keys
            || self.changed.iter().any(|id| def.is_key_column(*id));
        let mut returned = Vec::new();
        let mut held = rizzdb_core::ctx::Reservation::new(env.rc);

        if assigns_have_sub || returning_has_sub {
            // Materialize all updated rows against the pre-statement snapshot before mutating
            // any row, preserving PostgreSQL snapshot semantics for `UPDATE t SET c = (SELECT ...)`
            // and `UPDATE t ... RETURNING (SELECT ...)`.
            let ids = {
                let (rows, ids, _held) =
                    targets(&self.target, &self.key, &self.def, env.clone(), &*writer)?;
                for row in &rows {
                    cap.key(|| {
                        (!self.key.is_empty())
                            .then(|| self.key.iter().map(|&i| row[i].clone()).collect())
                    });
                }
                ids
            };
            let expr_plans: Vec<&RowExprPlan> = self
                .assigns
                .iter()
                .filter_map(|a| match a {
                    Assign::Expr(e) => Some(&e.plan),
                    _ => None,
                })
                .collect();
            let mut memos = RowExprMemos::new(expr_plans, env.rc.hash_seed());
            let mut pending: Vec<(RowId, Row, Row)> = Vec::with_capacity(ids.len());
            for id in &ids {
                env.rc.check_cancel()?;
                let Some(old) = writer.row(self.table, *id)? else {
                    continue;
                };
                let mut values: Vec<Value> = (0..def.columns.len())
                    .map(|i| {
                        old.slot(def, ColumnId::new(u16::try_from(i).expect("fits")))
                            .clone()
                    })
                    .collect();
                let mut out = vec![Value::Null; self.changed.len()];
                let mut expr_idx = 0usize;
                for (pos, (cid, assign)) in self.changed.iter().zip(&self.assigns).enumerate() {
                    let dt = def.columns[cid.index()].data_type;
                    let v = match assign {
                        Assign::Default(d) => default_value(def, *cid, d.as_ref(), &env)?,
                        Assign::Literal(v) => v.clone(),
                        Assign::Expr(e) => {
                            let input = e.build_input(&values, &[]);
                            let val =
                                memos.eval(expr_idx, &e.plan, &input, &env, &*writer, &mut held)?;
                            expr_idx += 1;
                            val
                        }
                        Assign::JoinedExpr { .. } => {
                            unreachable!("JoinedExpr dispatches through run_joined_or_multi_update")
                        }
                    };
                    let v = v.coerce_for_assignment_with_enums(dt, env.rc.time_zone(), &|id| {
                        env.rc.enum_def(id)
                    })?;
                    out[pos] = match def.constraints.type_bounds.get(cid) {
                        Some(&bound) => bound.enforce_assignment(v)?,
                        None => v,
                    };
                }
                for (cid, v) in self.changed.iter().zip(&out) {
                    values[cid.index()] = v.clone();
                }
                check_row(def, &self.checks, &values, &env)?;
                if self.returning.is_some() {
                    let live: Vec<Value> = def
                        .live_columns()
                        .map(|(cid, _)| values[cid.index()].clone())
                        .collect();
                    held.grow(
                        live.iter()
                            .map(rizzdb_core::query_memory::value_bytes)
                            .sum(),
                    )?;
                    returned.push(live);
                }
                let new = Row::new(values);
                held.grow(
                    new.values()
                        .iter()
                        .map(rizzdb_core::query_memory::value_bytes)
                        .sum(),
                )?;
                pending.push((*id, old, new));
            }
            let pre_returning = if returning_has_sub {
                self.returning
                    .as_ref()
                    .map(|r| r.project(&returned, &env, &*writer))
                    .transpose()?
            } else {
                None
            };
            let mut changed_rows = Vec::new();
            let mut affected = 0usize;
            for (rid, old, new) in pending {
                writer.update_row(self.table, rid, new.clone())?;
                if self.parent_keys {
                    changed_rows.push((old, new));
                }
                affected += 1;
            }
            if self.parent_keys {
                writer.parent_updated(def, &changed_rows, env.catalog_funcs, env.rc)?;
            }
            if self.child_keys {
                for id in &ids {
                    env.rc.check_cancel()?;
                    if let Some(row) = writer.row(self.table, *id)? {
                        writer.check_foreign_keys(def, &row)?;
                    }
                }
            }
            let returning = if returning_has_sub {
                pre_returning
            } else {
                self.returning
                    .as_ref()
                    .map(|r| r.project(&returned, &env, &*writer))
                    .transpose()?
            };
            return Ok(WriteResult {
                affected,
                returning,
                written_keys: None,
            });
        }

        let mut compute = |row: &Row, out: &mut [Value]| -> Result<()> {
            env.rc.check_cancel()?;
            let mut values: Vec<Value> = (0..def.columns.len())
                .map(|i| {
                    row.slot(def, ColumnId::new(u16::try_from(i).expect("fits")))
                        .clone()
                })
                .collect();
            for (pos, (id, assign)) in self.changed.iter().zip(&self.assigns).enumerate() {
                let dt = def.columns[id.index()].data_type;
                let v = match assign {
                    Assign::Default(d) => default_value(def, *id, d.as_ref(), &env)?,
                    Assign::Literal(v) => v.clone(),
                    Assign::Expr(e) => e.eval_pure(&values, &env)?,
                    Assign::JoinedExpr { .. } => {
                        unreachable!("JoinedExpr dispatches through run_joined_or_multi_update")
                    }
                };
                let v = v.coerce_for_assignment_with_enums(dt, env.rc.time_zone(), &|id| {
                    env.rc.enum_def(id)
                })?;
                out[pos] = match def.constraints.type_bounds.get(id) {
                    Some(&bound) => bound.enforce_assignment(v)?,
                    None => v,
                };
            }
            if self.checks.is_empty() && self.returning.is_none() {
                return Ok(());
            }
            for (id, v) in self.changed.iter().zip(out.iter()) {
                values[id.index()] = v.clone();
            }
            check_row(def, &self.checks, &values, &env)?;
            if self.returning.is_some() {
                let live: Vec<Value> = def
                    .live_columns()
                    .map(|(id, _)| values[id.index()].clone())
                    .collect();
                held.grow(
                    live.iter()
                        .map(rizzdb_core::query_memory::value_bytes)
                        .sum(),
                )?;
                returned.push(live);
            }
            Ok(())
        };

        // Fast bounded-memory path (`ADR-0081`): when no key capture is active and updates are
        // non-row-level, stream matching `RowId`s through `IdSpillBuffer` without materializing
        // target rows in memory.
        if !row_level
            && cap.0.is_none()
            && let Statement::Plan(p) = &self.target
        {
            let mut id_buf = writer.id_spill_buffer();
            let streamed = p.for_each_id(env.clone(), &*writer, |chunk| id_buf.push_slice(chunk));
            if let Some(res) = streamed {
                res?;
                let mut affected = 0usize;
                if !id_buf.is_empty() {
                    id_buf.for_each_chunk(4096, |chunk| {
                        affected +=
                            writer.update_rows(self.table, chunk, &self.changed, &mut compute)?;
                        Ok(())
                    })?;
                }
                let returning = self
                    .returning
                    .as_ref()
                    .map(|r| r.project(&returned, &env, &*writer))
                    .transpose()?;
                return Ok(WriteResult {
                    affected,
                    returning,
                    written_keys: None,
                });
            }
        }

        let ids = {
            let (rows, ids, _held) =
                targets(&self.target, &self.key, &self.def, env.clone(), &*writer)?;
            for row in &rows {
                cap.key(|| {
                    (!self.key.is_empty())
                        .then(|| self.key.iter().map(|&i| row[i].clone()).collect())
                });
            }
            ids
        };
        let affected = if ids.is_empty() {
            0
        } else if row_level {
            // One row at a time: a key may move, and the foreign keys see each old and new row.
            let mut changed_held = rizzdb_core::ctx::Reservation::new(env.rc);
            let mut changed_rows = Vec::new();
            let mut out = vec![Value::Null; self.changed.len()];
            let mut n = 0;
            for id in &ids {
                env.rc.check_cancel()?;
                let Some(old) = writer.row(self.table, *id)? else {
                    continue;
                };
                compute(&old, &mut out)?;
                let mut values: Vec<Value> = (0..def.columns.len())
                    .map(|i| {
                        old.slot(def, ColumnId::new(u16::try_from(i).expect("fits")))
                            .clone()
                    })
                    .collect();
                for (c, v) in self.changed.iter().zip(&out) {
                    values[c.index()] = v.clone();
                }
                let new = Row::new(values);
                writer.update_row(self.table, *id, new.clone())?;
                if self.parent_keys {
                    changed_held.grow(dml_row_bytes(&old).saturating_add(dml_row_bytes(&new)))?;
                    changed_rows.push((old, new));
                }
                n += 1;
            }
            writer.parent_updated(def, &changed_rows, env.catalog_funcs, env.rc)?;
            drop(changed_rows);
            drop(changed_held);
            if self.child_keys {
                for id in &ids {
                    env.rc.check_cancel()?;
                    if let Some(row) = writer.row(self.table, *id)? {
                        writer.check_foreign_keys(def, &row)?;
                    }
                }
            }
            n
        } else {
            writer.update_rows(self.table, &ids, &self.changed, &mut compute)?
        };
        let returning = self
            .returning
            .as_ref()
            .map(|r| r.project(&returned, &env, &*writer))
            .transpose()?;
        Ok(WriteResult {
            affected,
            returning,
            written_keys: None,
        })
    }
}

fn dml_row_bytes(row: &Row) -> usize {
    std::mem::size_of::<Row>().saturating_add(
        row.values()
            .iter()
            .map(|v| {
                std::mem::size_of::<Value>()
                    .saturating_add(rizzdb_core::query_memory::value_bytes(v))
            })
            .fold(0usize, usize::saturating_add),
    )
}

fn checks_call(checks: &[(Option<String>, RowSlots)], names: &[&str]) -> bool {
    checks.iter().any(|(_, c)| c.plan.calls(names))
}

/// Checks the table's `CHECK` constraints over `values` (indexed by column id): `TRUE` and
/// `NULL` pass.
fn check_row(
    def: &TableDef,
    checks: &[(Option<String>, RowSlots)],
    values: &[Value],
    env: &Env<'_>,
) -> Result<()> {
    for (name, check) in checks {
        match check.eval_pure(values, env)? {
            Value::Bool(true) | Value::Null => {}
            Value::Bool(false) => {
                return Err(Error::check_violation(
                    def.name.display_sql(),
                    name.clone()
                        .unwrap_or_else(|| format!("{}_check", def.name.name())),
                ));
            }
            other => {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::DatatypeMismatch,
                    message: format!("CHECK constraint must evaluate to boolean, found {other:?}"),
                });
            }
        }
    }
    Ok(())
}

/// The value of `DEFAULT` for column `id`: its default expression (`expr`) for the column's
/// type and bounds, or its storage default.
fn default_value(
    def: &TableDef,
    id: ColumnId,
    expr: Option<&(String, TypedExpr)>,
    env: &Env<'_>,
) -> Result<Value> {
    let dt = def.columns[id.index()].data_type;
    let v = match expr {
        None => def.insert_default_fallback(id).clone(),
        Some((sql, e)) => {
            if let Ok(Some(v)) = dt.parse_decimal_literal(sql.trim()) {
                v
            } else if let TypedExpr::Literal(Value::Text(s), _) = e
                && dt != DataType::Text
            {
                match dt {
                    DataType::Enum(_) | DataType::Array(rizzdb_core::ArrayElemType::Enum(_)) => dt
                        .parse_pg_text_param_with_enums(s, env.rc.time_zone(), &|id| {
                            env.rc.enum_def(id)
                        })?,
                    _ => dt.parse_assignment_value_in_tz(s, env.rc.time_zone())?,
                }
            } else {
                let val = crate::expr::eval_row(e, &[], &[], env)?;
                val.coerce_for_assignment_with_enums(dt, env.rc.time_zone(), &|id| {
                    env.rc.enum_def(id)
                })?
            }
        }
    };
    match def.constraints.type_bounds.get(&id) {
        Some(&bound) => bound.enforce_assignment(v),
        None => Ok(v),
    }
}

/// The row id of each of `rows` (the live columns of `def`): found by its primary key (at
/// positions `key`), or for a keyless table by the whole row.
fn row_ids(
    rows: &[Vec<Value>],
    key: &[usize],
    def: &TableDef,
    env: &Env<'_>,
    writer: &dyn Writer,
) -> Result<Vec<RowId>> {
    if key.is_empty() {
        return writer.row_ids_of(def, rows, env.rc);
    }
    let mut ids: Vec<RowId> = Vec::with_capacity(rows.len());
    for row in rows {
        env.rc.check_cancel()?;
        let k: Vec<Value> = key.iter().map(|&i| row[i].clone()).collect();
        let id = writer
            .row_id_by_pk(def.id, &k)?
            .ok_or_else(|| Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "a row the statement read has no primary-key entry".into(),
            })?;
        ids.push(id);
    }
    Ok(ids)
}

/// The rows of a write's target `plan` with the row id of each, and their bytes held against
/// the statement's memory: the ids as the plan's read finds them when it reads one table,
/// else by the primary key `key` (positions in a row) or the whole row.
fn targets<'a>(
    plan: &Statement,
    key: &[usize],
    def: &TableDef,
    env: Env<'a>,
    writer: &dyn Writer,
) -> Result<(
    Vec<Vec<Value>>,
    Vec<RowId>,
    rizzdb_core::ctx::Reservation<'a>,
)> {
    let storage: &dyn crate::storage::Storage = writer;
    let mut held = rizzdb_core::ctx::Reservation::new(env.rc);
    if let Statement::Plan(p) = plan
        && let Some(read) = p.rows_with_ids(env.clone(), storage, &mut held)
    {
        // The batches stay reserved while their rows are copied out: the rows count again.
        let (batches, ids) = read?;
        let mut rows = Vec::with_capacity(ids.len());
        for b in &batches {
            held.grow(rizzdb_core::query_memory::columns_bytes(
                b.columns(),
                b.len(),
            ))?;
            for i in 0..b.len() {
                rows.push(b.columns().iter().map(|c| c.get(i)).collect());
            }
        }
        return Ok((rows, ids, held));
    }
    let (rows, held) = collect(plan, env.clone(), writer)?;
    let ids = row_ids(&rows, key, def, &env, writer)?;
    Ok((rows, ids, held))
}

/// The rows of `plan`, and their bytes held against the statement's memory.
fn collect<'a>(
    plan: &Statement,
    env: Env<'a>,
    storage: &dyn Writer,
) -> Result<(Vec<Vec<Value>>, rizzdb_core::ctx::Reservation<'a>)> {
    let storage: &dyn crate::storage::Storage = storage;
    let mut held = rizzdb_core::ctx::Reservation::new(env.rc);
    let mut rows = Vec::new();
    for b in plan.run(env, storage)? {
        let b = b?;
        held.grow(rizzdb_core::query_memory::columns_bytes(
            b.columns(),
            b.len(),
        ))?;
        for i in 0..b.len() {
            rows.push(b.columns().iter().map(|c| c.get(i)).collect());
        }
    }
    Ok((rows, held))
}
