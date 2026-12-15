//! `INSERT`, `UPDATE` and `DELETE` as plan nodes over a child plan (ADR-0079): the child
//! plan finds the target rows, the node writes them through a [`Writer`] and projects
//! `RETURNING` over the rows it wrote.

use rizzdb_core::result::ResultSet;
use std::sync::Arc;

use rizzdb_core::{ColumnId, DataType, Error, Result, Row, RowId, TableDef, TableId, Value};
use rizzdb_sql::row_bind::{BoundReturning, BoundRowExpr, ReturningItem};
use rizzdb_sql::{BoundAssign, BoundDelete, BoundUpdate, TypedExpr};

use crate::expr::Env;
use crate::storage::Writer;
use crate::subquery::{self, Statement};

/// A planned write.
#[derive(Clone, Debug)]
pub(crate) enum Write {
    Delete(Box<Delete>),
    Update(Box<Update>),
}

/// `UPDATE`: the rows of `target`, found by their primary key, get new values of `changed`.
#[derive(Clone, Debug)]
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

/// An expression over a stored row; its slot `i` reads column `inputs[i]`.
#[derive(Clone, Debug)]
struct RowSlots {
    expr: TypedExpr,
    inputs: Vec<ColumnId>,
}

impl RowSlots {
    fn of(e: &BoundRowExpr) -> Option<Self> {
        if !crate::select::covered(&e.expr) {
            return None;
        }
        let inputs = e
            .inputs
            .iter()
            .map(|&(excluded, id)| (!excluded).then_some(id))
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            expr: e.expr.clone(),
            inputs,
        })
    }

    /// The value over `values`, indexed by column id.
    fn eval(&self, values: &[Value], env: &Env<'_>) -> Result<Value> {
        let input: Vec<Value> = self
            .inputs
            .iter()
            .map(|id| values[id.index()].clone())
            .collect();
        crate::expr::eval_row(&self.expr, &input, &[], env)
    }
}

/// `DELETE`: the rows of `target`, found by their primary key.
#[derive(Clone, Debug)]
pub(crate) struct Delete {
    table: TableId,
    target: Statement,
    /// The position of each primary-key column among the target's columns.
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
    Expr { expr: TypedExpr, inputs: Vec<usize> },
}

/// What a write did: the rows it affected, and its `RETURNING` rows.
#[derive(Debug)]
pub struct WriteResult {
    /// The rows inserted, updated or deleted.
    pub affected: usize,
    /// The `RETURNING` output, when the statement has one.
    pub returning: Option<ResultSet>,
}

/// Plans `d`, or `None` when its shape is not covered: a table without a primary key, or one
/// a foreign key references.
pub(crate) fn plan_delete(d: &BoundDelete, writer: &dyn Writer) -> Option<Write> {
    if d.def.primary_key.is_empty() || writer.referenced(d.table, None) {
        return None;
    }
    let live: Vec<_> = d.def.live_columns().map(|(id, _)| id).collect();
    let key = d
        .def
        .primary_key
        .iter()
        .map(|k| live.iter().position(|c| c == k))
        .collect::<Option<Vec<_>>>()?;
    let columns: Vec<(String, DataType)> = d.target.output_schema.clone();
    let target = subquery::plan(&subquery::inline_ctes(&d.target)?, &columns)?;
    let returning = match &d.returning {
        Some(r) => Some(Returning::of(r, &d.def)?),
        None => None,
    };
    Some(Write::Delete(Box::new(Delete {
        table: d.table,
        target,
        key,
        returning,
    })))
}

/// Plans `u`, or `None` when its shape is not covered: a table without a primary key, an
/// assigned key or foreign-key column, or one a foreign key references.
pub(crate) fn plan_update(u: &BoundUpdate, writer: &dyn Writer) -> Option<Write> {
    let def = &u.def;
    let changed: Vec<ColumnId> = u.assignments.iter().map(|(id, _)| *id).collect();
    if def.primary_key.is_empty()
        || changed.iter().any(|id| def.is_key_column(*id))
        || def
            .constraints
            .foreign_keys
            .iter()
            .any(|fk| fk.columns.iter().any(|c| changed.contains(c)))
        || writer.referenced(u.table, Some(&changed))
    {
        return None;
    }
    let live: Vec<_> = def.live_columns().map(|(id, _)| id).collect();
    let key = def
        .primary_key
        .iter()
        .map(|k| live.iter().position(|c| c == k))
        .collect::<Option<Vec<_>>>()?;
    let assigns = u
        .assignments
        .iter()
        .map(|(_, a)| {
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
        })
        .collect::<Option<Vec<_>>>()?;
    let checks = u
        .checks
        .iter()
        .map(|(name, e)| Some((name.clone(), RowSlots::of(e)?)))
        .collect::<Option<Vec<_>>>()?;
    let columns: Vec<(String, DataType)> = u.target.output_schema.clone();
    let target = subquery::plan(&subquery::inline_ctes(&u.target)?, &columns)?;
    let returning = match &u.returning {
        Some(r) => Some(Returning::of(r, def)?),
        None => None,
    };
    Some(Write::Update(Box::new(Update {
        table: u.table,
        def: def.clone(),
        target,
        key,
        changed,
        assigns,
        checks,
        returning,
    })))
}

impl Returning {
    fn of(r: &BoundReturning, def: &TableDef) -> Option<Self> {
        let live: Vec<_> = def.live_columns().map(|(id, _)| id).collect();
        let mut items = Vec::with_capacity(r.items.len());
        for item in &r.items {
            items.push(match item {
                ReturningItem::Wildcard => Item::Wildcard,
                ReturningItem::Expr(e) => {
                    if !crate::select::covered(&e.expr) {
                        return None;
                    }
                    let inputs = e
                        .inputs
                        .iter()
                        .map(|&(excluded, id)| {
                            (!excluded).then(|| live.iter().position(|c| *c == id))?
                        })
                        .collect::<Option<Vec<_>>>()?;
                    Item::Expr {
                        expr: e.expr.clone(),
                        inputs,
                    }
                }
            });
        }
        Some(Self {
            columns: r.columns.clone(),
            items,
        })
    }

    /// The `RETURNING` rows of `rows` (each the table's live columns).
    fn project(&self, rows: &[Vec<Value>], env: &Env<'_>) -> Result<ResultSet> {
        let mut held = rizzdb_core::ctx::Reservation::new(env.rc);
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            env.rc.check_cancel()?;
            let mut vals = Vec::with_capacity(self.columns.len());
            for item in &self.items {
                match item {
                    Item::Wildcard => vals.extend(row.iter().cloned()),
                    Item::Expr { expr, inputs } => {
                        let input: Vec<Value> = inputs.iter().map(|&i| row[i].clone()).collect();
                        vals.push(crate::expr::eval_row(expr, &input, &[], env)?);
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

    fn reads_clock(&self) -> bool {
        self.items.iter().any(|i| match i {
            Item::Wildcard => false,
            Item::Expr { expr, .. } => crate::select::reads_clock_expr(expr),
        })
    }
}

impl Write {
    pub(crate) fn returning(&self) -> Option<&Returning> {
        match self {
            Self::Delete(d) => d.returning.as_ref(),
            Self::Update(u) => u.returning.as_ref(),
        }
    }

    pub(crate) fn reads_clock(&self) -> bool {
        match self {
            Self::Delete(d) => {
                d.target.reads_clock() || d.returning.as_ref().is_some_and(Returning::reads_clock)
            }
            Self::Update(u) => {
                u.target.reads_clock()
                    || u.returning.as_ref().is_some_and(Returning::reads_clock)
                    || u.assigns.iter().any(|a| match a {
                        Assign::Default(d) => d
                            .as_ref()
                            .is_some_and(|(_, e)| crate::select::reads_clock_expr(e)),
                        Assign::Literal(_) => false,
                        Assign::Expr(e) => crate::select::reads_clock_expr(&e.expr),
                    })
            }
        }
    }

    pub(crate) fn table(&self) -> TableId {
        match self {
            Self::Delete(d) => d.table,
            Self::Update(u) => u.table,
        }
    }

    pub(crate) fn tables(&self) -> Box<dyn Iterator<Item = TableId> + '_> {
        match self {
            Self::Delete(d) => Box::new(std::iter::once(d.table).chain(d.target.tables())),
            Self::Update(u) => Box::new(std::iter::once(u.table).chain(u.target.tables())),
        }
    }

    pub(crate) fn run(&self, env: Env<'_>, writer: &mut dyn Writer) -> Result<WriteResult> {
        match self {
            Self::Delete(d) => d.run(env, writer),
            Self::Update(u) => u.run(env, writer),
        }
    }
}

impl Delete {
    fn run(&self, env: Env<'_>, writer: &mut dyn Writer) -> Result<WriteResult> {
        let (rows, _held) = collect(&self.target, env, &*writer)?;
        let ids = row_ids(&rows, &self.key, self.table, &env, &*writer)?;
        let affected = if ids.is_empty() {
            0
        } else {
            writer.delete_rows(self.table, &ids)?
        };
        let returning = self
            .returning
            .as_ref()
            .map(|r| r.project(&rows, &env))
            .transpose()?;
        Ok(WriteResult {
            affected,
            returning,
        })
    }
}

impl Update {
    fn run(&self, env: Env<'_>, writer: &mut dyn Writer) -> Result<WriteResult> {
        let ids = {
            let (rows, _held) = collect(&self.target, env, &*writer)?;
            row_ids(&rows, &self.key, self.table, &env, &*writer)?
        };
        let def = &*self.def;
        let mut returned = Vec::new();
        let mut held = rizzdb_core::ctx::Reservation::new(env.rc);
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
                    Assign::Expr(e) => e.eval(&values, &env)?,
                };
                let v = v.coerce_numeric_literal(dt)?;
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
            for (name, check) in &self.checks {
                match check.eval(&values, &env)? {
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
                            message: format!(
                                "CHECK constraint must evaluate to boolean, found {other:?}"
                            ),
                        });
                    }
                }
            }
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
        let affected = if ids.is_empty() {
            0
        } else {
            writer.update_rows(self.table, &ids, &self.changed, &mut compute)?
        };
        let returning = self
            .returning
            .as_ref()
            .map(|r| r.project(&returned, &env))
            .transpose()?;
        Ok(WriteResult {
            affected,
            returning,
        })
    }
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
            } else {
                let val = crate::expr::eval_row(e, &[], &[], env)?;
                match &val {
                    Value::Text(s) if dt != DataType::Text => match dt.parse_assignment_value(s) {
                        Ok(v) => v,
                        Err(Error::NumericOverflow) => return Err(Error::NumericOverflow),
                        Err(_) => val.coerce_numeric_literal(dt)?,
                    },
                    _ => val.coerce_numeric_literal(dt)?,
                }
            }
        }
    };
    match def.constraints.type_bounds.get(&id) {
        Some(&bound) => bound.enforce_assignment(v),
        None => Ok(v),
    }
}

/// The row id of each of `rows`, found by its primary key (at positions `key`).
fn row_ids(
    rows: &[Vec<Value>],
    key: &[usize],
    table: TableId,
    env: &Env<'_>,
    writer: &dyn Writer,
) -> Result<Vec<RowId>> {
    let mut ids: Vec<RowId> = Vec::with_capacity(rows.len());
    for row in rows {
        env.rc.check_cancel()?;
        let k: Vec<Value> = key.iter().map(|&i| row[i].clone()).collect();
        let id = writer
            .row_id_by_pk(table, &k)?
            .ok_or_else(|| Error::InvalidQuery {
                message: "a row the statement read has no primary-key entry".into(),
            })?;
        ids.push(id);
    }
    Ok(ids)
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
