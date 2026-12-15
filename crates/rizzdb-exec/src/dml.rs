//! `INSERT`, `UPDATE` and `DELETE` as plan nodes over a child plan (ADR-0079): the child
//! plan finds the target rows, the node writes them through a [`Writer`] and projects
//! `RETURNING` over the rows it wrote.

use rizzdb_core::result::ResultSet;
use rizzdb_core::{DataType, Error, Result, RowId, TableDef, TableId, Value};
use rizzdb_sql::row_bind::{BoundReturning, ReturningItem};
use rizzdb_sql::{BoundDelete, TypedExpr};

use crate::expr::Env;
use crate::storage::Writer;
use crate::subquery::{self, Statement};

/// A planned write.
#[derive(Clone, Debug)]
pub(crate) enum Write {
    Delete(Box<Delete>),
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
    if d.def.primary_key.is_empty() || writer.referenced(d.table) {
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
        }
    }

    pub(crate) fn reads_clock(&self) -> bool {
        match self {
            Self::Delete(d) => {
                d.target.reads_clock() || d.returning.as_ref().is_some_and(Returning::reads_clock)
            }
        }
    }

    pub(crate) fn table(&self) -> TableId {
        match self {
            Self::Delete(d) => d.table,
        }
    }

    pub(crate) fn tables(&self) -> Box<dyn Iterator<Item = TableId> + '_> {
        match self {
            Self::Delete(d) => Box::new(std::iter::once(d.table).chain(d.target.tables())),
        }
    }

    pub(crate) fn run(&self, env: Env<'_>, writer: &mut dyn Writer) -> Result<WriteResult> {
        match self {
            Self::Delete(d) => d.run(env, writer),
        }
    }
}

impl Delete {
    fn run(&self, env: Env<'_>, writer: &mut dyn Writer) -> Result<WriteResult> {
        let (rows, _held) = collect(&self.target, env, &*writer)?;
        let mut ids: Vec<RowId> = Vec::with_capacity(rows.len());
        for row in &rows {
            env.rc.check_cancel()?;
            let key: Vec<Value> = self.key.iter().map(|&i| row[i].clone()).collect();
            let id = writer
                .row_id_by_pk(self.table, &key)?
                .ok_or_else(|| Error::InvalidQuery {
                    message: "a row the DELETE read has no primary-key entry".into(),
                })?;
            ids.push(id);
        }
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
