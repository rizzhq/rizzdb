//! `INSERT`, `UPDATE` and `DELETE` as plan nodes over a child plan (ADR-0079): the child
//! plan finds the target rows, the node writes them through a [`Writer`] and projects
//! `RETURNING` over the rows it wrote.

use rizzdb_core::result::ResultSet;
use std::sync::Arc;

use rizzdb_core::{ColumnId, DataType, Error, Result, Row, RowId, TableDef, TableId, Value};
use rizzdb_sql::row_bind::{BoundReturning, BoundRowExpr, ReturningItem};
use rizzdb_sql::{
    BoundAssign, BoundDelete, BoundInsert, BoundInsertSource, BoundUpdate, TypedExpr,
};

use crate::expr::Env;
use crate::storage::{Storage, Writer};
use crate::subquery::{self, RowExprMemos, RowExprPlan, Statement};

/// A planned write.
#[derive(Clone, Debug)]
pub(crate) enum Write {
    Delete(Box<Delete>),
    Update(Box<Update>),
    Insert(Box<Insert>),
}

/// `INSERT`: rows from `VALUES` or a query, completed with defaults and checked.
#[derive(Clone, Debug)]
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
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
    defaults: std::collections::HashMap<ColumnId, (String, TypedExpr)>,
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
enum Arbiter {
    PrimaryKey,
    UniqueIndex(rizzdb_core::IndexId),
    /// The primary key, then each unique index.
    Any(Vec<rizzdb_core::IndexId>),
}

#[derive(Clone, Debug)]
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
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

/// `UPDATE`: the rows of `target`, found by their primary key, get new values of `changed`.
#[derive(Clone, Debug)]
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
pub(crate) struct Update {
    table: TableId,
    def: Arc<TableDef>,
    target: Statement,
    /// The position of each primary-key column among the target's columns.
    key: Vec<usize>,
    /// The assigned columns, and the new value of each.
    changed: Vec<ColumnId>,
    assigns: Vec<Assign>,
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
}

/// An expression over a stored row (and, in `ON CONFLICT`, the `EXCLUDED` row); its slot `i`
/// reads column `inputs[i].1` of the `EXCLUDED` row when `inputs[i].0`.
#[derive(Clone, Debug)]
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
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

/// `DELETE`: the rows of `target`, found by their primary key.
#[derive(Clone, Debug)]
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
pub(crate) struct Delete {
    table: TableId,
    def: Arc<TableDef>,
    /// Whether a foreign key references the table: its actions apply to the deleted rows.
    referenced: bool,
    target: Statement,
    /// The position of each primary-key column among the target's columns.
    key: Vec<usize>,
    returning: Option<Returning>,
}

/// A `RETURNING` list over a row of the table's live columns.
#[derive(Clone, Debug)]
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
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
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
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
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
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
    let (target, key) = plan_target(&mut d.target, key, returning.is_none())?;
    Some(Write::Delete(Box::new(Delete {
        table: d.table,
        def: d.def.clone(),
        referenced: writer.referenced(d.table, None),
        target,
        key,
        returning,
    })))
}

/// Plans `u`, or `None` when an expression's shape is not covered.
pub(crate) fn plan_update(u: &mut BoundUpdate, writer: &dyn Writer) -> Option<Write> {
    let def = &u.def;
    let changed: Vec<ColumnId> = u.assignments.iter().map(|(id, _)| *id).collect();
    let child_keys = def
        .constraints
        .foreign_keys
        .iter()
        .any(|fk| fk.columns.iter().any(|c| changed.contains(c)));
    let parent_keys = writer.referenced(u.table, Some(&changed));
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
    let checks = u
        .checks
        .iter()
        .map(|(name, e)| Some((name.clone(), RowSlots::of(e)?)))
        .collect::<Option<Vec<_>>>()?;
    let returning = match &u.returning {
        Some(r) => Some(Returning::of(r, def)?),
        None => None,
    };
    let (target, key) = plan_target(&mut u.target, key, returning.is_none())?;
    Some(Write::Update(Box::new(Update {
        table: u.table,
        def: def.clone(),
        target,
        key,
        changed,
        assigns,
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
            let arbiter = arbiter(def, oc.target.as_deref(), &writer.unique_indexes(i.table))?;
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

/// The arbiter of `ON CONFLICT (target)`: the primary key or the unique index on exactly the
/// `target` columns (sorted), or with no target any of them.
fn arbiter(
    def: &TableDef,
    target: Option<&[ColumnId]>,
    unique: &[(rizzdb_core::IndexId, Vec<ColumnId>)],
) -> Result<Arbiter> {
    let Some(target) = target else {
        return Ok(Arbiter::Any(unique.iter().map(|(id, _)| *id).collect()));
    };
    let mut pk = def.primary_key.clone();
    pk.sort();
    if !pk.is_empty() && target == pk.as_slice() {
        return Ok(Arbiter::PrimaryKey);
    }
    unique
        .iter()
        .find(|(_, cols)| {
            let mut cols = cols.clone();
            cols.sort();
            cols == target
        })
        .map(|(id, _)| Arbiter::UniqueIndex(*id))
        .ok_or_else(|| Error::InvalidQuery {
            message:
                "there is no unique or exclusion constraint matching the ON CONFLICT specification"
                    .to_owned(),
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
            });
        }
        Some(Self {
            columns: r.columns.clone(),
            items,
        })
    }

    /// The `RETURNING` rows of `rows` (each the table's live columns).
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
        let mut memos = RowExprMemos::new(expr_plans);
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
            _ => Vec::new(),
        })
        .collect()
}

fn assign_number_scans(assigns: &mut [Assign], next: &mut usize) {
    for a in assigns {
        if let Assign::Expr(e) = a {
            e.plan.number_scans(next);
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

    pub(crate) fn calls(&self, names: &[&str]) -> bool {
        match self {
            Self::Delete(d) => {
                d.target.calls(names) || d.returning.as_ref().is_some_and(|r| r.calls(names))
            }
            Self::Update(u) => {
                u.target.calls(names)
                    || u.returning.as_ref().is_some_and(|r| r.calls(names))
                    || checks_call(&u.checks, names)
                    || u.assigns.iter().any(|a| match a {
                        Assign::Default(d) => d
                            .as_ref()
                            .is_some_and(|(_, e)| crate::select::calls_expr(e, names)),
                        Assign::Literal(_) => false,
                        Assign::Expr(e) => e.plan.calls(names),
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
                                })
                        })
                    || i.defaults
                        .values()
                        .any(|(_, e)| crate::select::calls_expr(e, names))
                    || match &i.source {
                        InsertSource::Select(s) => s.calls(names),
                        InsertSource::Values(rows) => rows.iter().flatten().any(|a| match a {
                            Assign::Expr(e) => e.plan.calls(names),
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
        let (rows, ids, mut _held) = targets(&self.target, &self.key, &self.def, env, &*writer)?;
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
        let affected = if ids.is_empty() {
            0
        } else {
            writer.delete_rows(self.table, &ids)?
        };
        writer.parent_deleted(&self.def, &deleted, env.rc)?;
        let returning = self
            .returning
            .as_ref()
            .map(|r| r.project(&rows, &env, &*writer))
            .transpose()?;
        Ok(WriteResult {
            affected,
            returning,
            written_keys: None,
        })
    }
}

impl Update {
    fn run(&self, env: Env<'_>, writer: &mut dyn Writer, cap: &mut Capture) -> Result<WriteResult> {
        let def = &*self.def;
        let assigns_have_sub = self.assigns.iter().any(|a| match a {
            Assign::Expr(e) => e.has_subqueries(),
            _ => false,
        });
        let row_level = self.child_keys
            || self.parent_keys
            || self.changed.iter().any(|id| def.is_key_column(*id));
        let mut returned = Vec::new();
        let mut held = rizzdb_core::ctx::Reservation::new(env.rc);

        if assigns_have_sub {
            // Materialize all updated rows against the pre-statement snapshot before mutating
            // any row, preserving PostgreSQL snapshot semantics for `UPDATE t SET c = (SELECT ...)`.
            let ids = {
                let (rows, ids, _held) =
                    targets(&self.target, &self.key, &self.def, env, &*writer)?;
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
            let mut memos = RowExprMemos::new(expr_plans);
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
                    };
                    let v = v.coerce_for_assignment(dt)?;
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
                writer.parent_updated(def, &changed_rows, env.rc)?;
            }
            if self.child_keys {
                for id in &ids {
                    env.rc.check_cancel()?;
                    if let Some(row) = writer.row(self.table, *id)? {
                        writer.check_foreign_keys(def, &row)?;
                    }
                }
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
                };
                let v = v.coerce_for_assignment(dt)?;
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
            let streamed = p.for_each_id(env, &*writer, |chunk| id_buf.push_slice(chunk));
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
            let (rows, ids, _held) = targets(&self.target, &self.key, &self.def, env, &*writer)?;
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
            writer.parent_updated(def, &changed_rows, env.rc)?;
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

impl Insert {
    fn run(&self, env: Env<'_>, writer: &mut dyn Writer, cap: &mut Capture) -> Result<WriteResult> {
        let def = &*self.def;
        let mut returned = Vec::new();
        let mut held = rizzdb_core::ctx::Reservation::new(env.rc);
        let mut affected = 0;
        // The rows this statement inserted or updated: `DO UPDATE` may not touch one twice.
        let mut targets: std::collections::HashSet<RowId> = std::collections::HashSet::new();
        let track = self.conflict.as_ref().is_some_and(|c| c.update.is_some());
        let has_fks = !def.constraints.foreign_keys.is_empty();
        let parent_refs = self.conflict.as_ref().is_some_and(|c| c.referenced);
        // Rows to check against their parents once all are written (a row may reference one
        // the same statement writes), and the conflict updates of referenced rows.
        let mut fk_rows: Vec<RowId> = Vec::new();
        let mut parent_changes: Vec<(Row, Row)> = Vec::new();
        let mut aux_held = rizzdb_core::ctx::Reservation::new(env.rc);
        let mut record = |row: &Row| -> Result<()> {
            cap.key(|| {
                (!def.primary_key.is_empty()).then(|| {
                    def.primary_key
                        .iter()
                        .map(|k| row.values()[k.index()].clone())
                        .collect()
                })
            });
            if self.returning.is_some() {
                let live: Vec<Value> = def
                    .live_columns()
                    .map(|(id, _)| row.values()[id.index()].clone())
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
        let mut write = |values: Vec<Value>, writer: &mut dyn Writer| -> Result<()> {
            // Every proposed row is complete and checked before its conflict is probed, as in
            // PostgreSQL, even when it is then skipped or rewritten.
            let row = self.finish_row(values, &env)?;
            if let Some(c) = &self.conflict
                && let Some(rid) = self.probe(c, &row, &*writer)?
            {
                let Some(u) = &c.update else {
                    return Ok(());
                };
                if targets.contains(&rid) {
                    return Err(Error::CardinalityViolation {
                        message: "ON CONFLICT DO UPDATE command cannot affect row a second time"
                            .to_owned(),
                    });
                }
                let existing = writer
                    .row(self.table, rid)?
                    .ok_or_else(|| Error::InvalidQuery {
                        message: "conflicting row disappeared during ON CONFLICT DO UPDATE"
                            .to_owned(),
                    })?;
                let old: Vec<Value> = (0..def.columns.len())
                    .map(|i| {
                        existing
                            .slot(def, ColumnId::new(u16::try_from(i).expect("fits")))
                            .clone()
                    })
                    .collect();
                if let Some(f) = &u.filter
                    && !crate::expr::expect_bool_condition(
                        f.eval_with(&old, row.values(), &env, &*writer)?,
                        "ON CONFLICT WHERE",
                    )?
                {
                    return Ok(());
                }
                let mut values = old.clone();
                for (id, assign) in u.changed.iter().zip(&u.assigns) {
                    let v = match assign {
                        Assign::Default(d) => default_value(def, *id, d.as_ref(), &env)?,
                        Assign::Literal(v) => v.clone(),
                        Assign::Expr(e) => e.eval_with(&old, row.values(), &env, &*writer)?,
                    };
                    values[id.index()] =
                        v.coerce_for_assignment(def.columns[id.index()].data_type)?;
                }
                let updated = self.finish_row(values, &env)?;
                record(&updated)?;
                if has_fks {
                    aux_held.grow(std::mem::size_of::<RowId>())?;
                    fk_rows.push(rid);
                }
                if parent_refs {
                    aux_held
                        .grow(dml_row_bytes(&existing).saturating_add(dml_row_bytes(&updated)))?;
                    parent_changes.push((existing, updated.clone()));
                }
                writer.update_row(self.table, rid, updated)?;
                if targets.insert(rid) {
                    aux_held.grow(std::mem::size_of::<RowId>().saturating_mul(2))?;
                }
                affected += 1;
                return Ok(());
            }
            record(&row)?;
            let rid = writer.insert_row(self.table, row)?;
            if track && targets.insert(rid) {
                aux_held.grow(std::mem::size_of::<RowId>().saturating_mul(2))?;
            }
            if has_fks {
                aux_held.grow(std::mem::size_of::<RowId>())?;
                fk_rows.push(rid);
            }
            affected += 1;
            Ok(())
        };
        match &self.source {
            InsertSource::Values(rows) => {
                let values_have_sub = rows.iter().flatten().any(|a| match a {
                    Assign::Expr(e) => e.has_subqueries(),
                    _ => false,
                });
                if values_have_sub {
                    // Materialize all VALUES rows before writing so self-referencing subqueries
                    // in multi-row VALUES observe the pre-statement snapshot (PostgreSQL).
                    let mut prep_held = rizzdb_core::ctx::Reservation::new(env.rc);
                    let mut prepared_rows = Vec::with_capacity(rows.len());
                    for row in rows {
                        env.rc.check_cancel()?;
                        let mut values = self.defaults_row(&self.slots[..row.len()], &env)?;
                        for (id, assign) in self.slots.iter().zip(row) {
                            let dt = def.columns[id.index()].data_type;
                            values[id.index()] = match assign {
                                Assign::Default(_) => {
                                    default_value(def, *id, self.defaults.get(id), &env)?
                                }
                                Assign::Literal(v) => v.clone().coerce_for_assignment(dt)?,
                                Assign::Expr(e) => e
                                    .eval_with(&[], &[], &env, &*writer)?
                                    .coerce_for_assignment(dt)?,
                            };
                        }
                        prep_held.grow(
                            values
                                .iter()
                                .map(rizzdb_core::query_memory::value_bytes)
                                .sum(),
                        )?;
                        prepared_rows.push(values);
                    }
                    for values in prepared_rows {
                        write(values, writer)?;
                    }
                    drop(prep_held);
                } else {
                    for row in rows {
                        env.rc.check_cancel()?;
                        let mut values = self.defaults_row(&self.slots[..row.len()], &env)?;
                        for (id, assign) in self.slots.iter().zip(row) {
                            let dt = def.columns[id.index()].data_type;
                            values[id.index()] = match assign {
                                Assign::Default(_) => {
                                    default_value(def, *id, self.defaults.get(id), &env)?
                                }
                                Assign::Literal(v) => v.clone().coerce_for_assignment(dt)?,
                                Assign::Expr(e) => {
                                    e.eval_pure(&[], &env)?.coerce_for_assignment(dt)?
                                }
                            };
                        }
                        write(values, writer)?;
                    }
                }
            }
            InsertSource::Select(plan) => {
                // Stream the source through a bounded-memory `RowSpillBuffer` before the first
                // write: preserves self-insert snapshot semantics while keeping memory bounded
                // (`ADR-0081`).
                let mut row_buf = writer.row_spill_buffer();
                {
                    let storage: &dyn crate::storage::Storage = &*writer;
                    for b in plan.run(env, storage)? {
                        let b = b?;
                        for i in 0..b.len() {
                            env.rc.check_cancel()?;
                            let vals: Vec<Value> = b.columns().iter().map(|c| c.get(i)).collect();
                            row_buf.push(vals)?;
                        }
                    }
                }
                let arity = row_buf.first_arity().unwrap_or(self.slots.len());
                if arity > self.slots.len() {
                    return Err(Error::InvalidQuery {
                        message: format!(
                            "INSERT ... SELECT expected at most {} columns, got {}",
                            self.slots.len(),
                            arity
                        ),
                    });
                }
                let provided_slots: Vec<ColumnId> = self.slots[..arity]
                    .iter()
                    .copied()
                    .filter(|id| !self.overridden_slots.contains(id))
                    .collect();
                row_buf.for_each_row(|row| {
                    env.rc.check_cancel()?;
                    let mut values = self.defaults_row(&provided_slots, &env)?;
                    for (id, v) in self.slots[..arity].iter().zip(row) {
                        if !self.overridden_slots.contains(id) {
                            values[id.index()] =
                                v.coerce_for_assignment(def.columns[id.index()].data_type)?;
                        }
                    }
                    write(values, writer)
                })?;
            }
        }
        writer.parent_updated(def, &parent_changes, env.rc)?;
        for rid in fk_rows {
            env.rc.check_cancel()?;
            if let Some(row) = writer.row(self.table, rid)? {
                writer.check_foreign_keys(def, &row)?;
            }
        }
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

    /// The existing row `row` conflicts with under `c`'s arbiter.
    fn probe(&self, c: &Conflict, row: &Row, writer: &dyn Writer) -> Result<Option<RowId>> {
        let def = &*self.def;
        let pk = || -> Result<Option<RowId>> {
            if def.primary_key.is_empty() {
                return Ok(None);
            }
            let mut key = Vec::with_capacity(def.primary_key.len());
            for id in &def.primary_key {
                match &row.values()[id.index()] {
                    Value::Null => return Ok(None),
                    v => key.push(v.clone()),
                }
            }
            writer.row_id_by_pk(self.table, &key)
        };
        match &c.arbiter {
            Arbiter::PrimaryKey => pk(),
            Arbiter::UniqueIndex(ix) => writer.row_id_by_unique_index(self.table, *ix, row),
            Arbiter::Any(ixs) => {
                if let Some(rid) = pk()? {
                    return Ok(Some(rid));
                }
                for ix in ixs {
                    if let Some(rid) = writer.row_id_by_unique_index(self.table, *ix, row)? {
                        return Ok(Some(rid));
                    }
                }
                Ok(None)
            }
        }
    }

    /// A new row: the default of every live column outside `specified`, `NULL` elsewhere.
    fn defaults_row(&self, specified: &[ColumnId], env: &Env<'_>) -> Result<Vec<Value>> {
        let def = &*self.def;
        (0..def.columns.len())
            .map(|i| {
                let id = ColumnId::new(u16::try_from(i).expect("columns fit in u16"));
                if def.is_dropped(id) || specified.contains(&id) {
                    Ok(Value::Null)
                } else {
                    default_value(def, id, self.defaults.get(&id), env)
                }
            })
            .collect()
    }

    /// `values` bounded to the column types and checked: the row to write.
    fn finish_row(&self, mut values: Vec<Value>, env: &Env<'_>) -> Result<Row> {
        let def = &*self.def;
        def.apply_type_bounds(&mut values)?;
        let row = Row::new(values);
        def.check_row(&row)?;
        check_row(def, &self.checks, row.values(), env)?;
        Ok(row)
    }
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
                return Err(Error::CheckViolation {
                    table: def.name.clone(),
                    constraint: name
                        .clone()
                        .unwrap_or_else(|| format!("{}_check", def.name)),
                });
            }
            other => {
                return Err(Error::InvalidQuery {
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
        None => def.default_of(id).clone(),
        Some((sql, e)) => {
            if let Ok(Some(v)) = dt.parse_decimal_literal(sql.trim()) {
                v
            } else if let TypedExpr::Literal(Value::Text(s), _) = e
                && dt != DataType::Text
            {
                dt.parse_assignment_value(s)?
            } else {
                let val = crate::expr::eval_row(e, &[], &[], env)?;
                val.coerce_for_assignment(dt)?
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
        && let Some(read) = p.rows_with_ids(env, storage, &mut held)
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
    let (rows, held) = collect(plan, env, writer)?;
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
