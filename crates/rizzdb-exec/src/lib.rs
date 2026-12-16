//! The query engine (ADR-0079): a bound statement of `rizzdb-sql` becomes a logical plan, an
//! optimized plan and push pipelines of operators (ADR-0078) that stream rows.
//!
//! It is built beside the old engine (`rizzdb-query`) in slices; a statement shape no slice
//! covers yet prepares to `None`, and the old engine runs it. Under `rizzdb-query`'s `testing`
//! feature every covered statement runs through both engines and their results are compared
//! (the old-versus-new differential).

mod access;
pub mod agg;
mod aggregate;
#[doc(hidden)]
pub mod aggregator;
pub mod cache;
pub mod cost;
pub mod ctx;
mod decorrelate;
#[doc(hidden)]
pub mod distinct;
mod dml;
mod explain;
pub mod expr;
mod fk;
mod fts;
pub mod funcs;
mod join;
#[doc(hidden)]
pub mod kernels;
mod keyset;
pub mod meter;
mod regex;
mod rules;
mod select;
pub mod storage;
mod subquery;
pub mod vector;

use rizzdb_core::result::ResultSet;
use rizzdb_core::semantics::CastRegistry;
use rizzdb_core::{DataType, Error, Result, ResultBatch, Value};
use rizzdb_sql::BoundStatement;

use crate::ctx::QueryCtx;
use crate::expr::Env;
use crate::storage::Storage;

/// A statement prepared for execution: its plan, reusable with any parameter values of its
/// parameter types.
#[derive(Clone, Debug)]
pub struct Prepared {
    params: Vec<DataType>,
    columns: Vec<(String, DataType)>,
    plan: subquery::Statement,
    /// What the plan calls, found once at prepare.
    calls: Calls,
}

/// Which functions a plan calls that the caller answers from outside the plan: the clock and
/// the system catalog.
#[derive(Clone, Copy, Debug)]
struct Calls {
    clock: bool,
    catalog: bool,
}

impl Calls {
    fn of(plan_calls: impl Fn(&[&str]) -> bool) -> Self {
        Self {
            clock: plan_calls(&select::CLOCK_FUNCTIONS),
            catalog: plan_calls(&funcs::CATALOG_FUNCTIONS),
        }
    }
}

/// The output batches of an execution, pulled one at a time; dropping it stops the reads.
pub type Output<'a> = Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>;

/// Prepares `stmt`, or `None` when its shape is not covered yet.
///
/// # Errors
///
/// None yet; planning errors of later stages.
pub fn prepare(stmt: &BoundStatement) -> Result<Option<Prepared>> {
    let BoundStatement::Query(q) = stmt else {
        return Ok(None);
    };
    let Some(mut select) = subquery::inline_ctes(&q.select) else {
        return Ok(None);
    };
    rules::check_outer_aggregates(&q.select)?;
    subquery::check_grouping(&select)?;
    subquery::flatten_derived(&mut select);
    decorrelate::decorrelate(&mut select);
    let Some(plan) = subquery::plan(&select, &q.columns) else {
        rules::uncovered_error(&select)?;
        return Ok(None);
    };
    Ok(Some(Prepared {
        params: q.params.clone(),
        columns: q.columns.clone(),
        calls: Calls::of(|names| plan.calls(names)),
        plan,
    }))
}

pub use dml::WriteResult;
pub use rules::check_outer_aggregates;
pub use storage::Writer;

/// A write (`INSERT`, `UPDATE`, `DELETE`) prepared for execution.
#[derive(Clone, Debug)]
pub struct PreparedWrite {
    params: Vec<DataType>,
    plan: dml::Write,
    calls: Calls,
}

/// Prepares the write `stmt` against `writer`'s catalog, or `None` when it is not a write or
/// its shape is not covered yet.
///
/// # Errors
///
/// `InvalidQuery` for `ON CONFLICT` columns no unique constraint matches.
pub fn prepare_write(stmt: BoundStatement, writer: &dyn Writer) -> Result<Option<PreparedWrite>> {
    Ok(match stmt {
        BoundStatement::Delete(mut d) => {
            decorrelate::decorrelate(&mut d.target);
            dml::plan_delete(&mut d, writer).map(|plan| PreparedWrite {
                params: std::mem::take(&mut d.params),
                calls: Calls::of(|names| plan.calls(names)),
                plan,
            })
        }
        BoundStatement::Update(mut u) => {
            decorrelate::decorrelate(&mut u.target);
            dml::plan_update(&mut u, writer).map(|plan| PreparedWrite {
                params: std::mem::take(&mut u.params),
                calls: Calls::of(|names| plan.calls(names)),
                plan,
            })
        }
        BoundStatement::Insert(mut i) => {
            if let rizzdb_sql::BoundInsertSource::Select(sel) = &mut i.source {
                decorrelate::decorrelate(sel);
            }
            dml::plan_insert(&i, writer)?.map(|plan| PreparedWrite {
                params: std::mem::take(&mut i.params),
                calls: Calls::of(|names| plan.calls(names)),
                plan,
            })
        }
        _ => None,
    })
}

impl PreparedWrite {
    /// The `RETURNING` columns, when the statement has a `RETURNING` list.
    #[must_use]
    pub fn returning_columns(&self) -> Option<&[(String, DataType)]> {
        self.plan.returning().map(dml::Returning::columns)
    }

    /// Whether the statement reads the statement time.
    #[must_use]
    pub fn reads_clock(&self) -> bool {
        self.calls.clock
    }

    /// Whether the statement calls a function that reads the system catalog
    /// ([`funcs::CATALOG_FUNCTIONS`]), which the context's catalog functions answer.
    #[must_use]
    pub fn calls_catalog(&self) -> bool {
        self.calls.catalog
    }

    /// The table the statement writes.
    #[must_use]
    pub fn table(&self) -> rizzdb_core::TableId {
        self.plan.table()
    }

    /// The base tables the statement reads, the written table included.
    pub fn tables(&self) -> impl Iterator<Item = rizzdb_core::TableId> + '_ {
        self.plan.tables()
    }

    /// Runs the write with `params` through `writer`.
    ///
    /// # Errors
    ///
    /// The statement's error; the caller rolls its writes back to before the statement.
    pub fn execute(
        &self,
        params: &[Value],
        ctx: &QueryCtx,
        writer: &mut dyn Writer,
    ) -> Result<WriteResult> {
        self.run(params, ctx, writer, false)
    }

    /// [`Self::execute`], recording the written rows' keys in
    /// [`WriteResult::written_keys`] (the old-versus-new differential).
    ///
    /// # Errors
    ///
    /// As [`Self::execute`].
    #[doc(hidden)]
    pub fn execute_capturing(
        &self,
        params: &[Value],
        ctx: &QueryCtx,
        writer: &mut dyn Writer,
    ) -> Result<WriteResult> {
        self.run(params, ctx, writer, true)
    }

    fn run(
        &self,
        params: &[Value],
        ctx: &QueryCtx,
        writer: &mut dyn Writer,
        capture: bool,
    ) -> Result<WriteResult> {
        let params = bind_param_values(&self.params, params)?;
        let env = Env {
            params: &params,
            rc: ctx,
            catalog_funcs: ctx.catalog_funcs().map(|f| f as &expr::CatalogFuncs),
        };
        self.plan.run(env, writer, capture)
    }
}

/// `params` as values of the parameter types `types`.
fn bind_param_values<'a>(
    types: &[DataType],
    params: &'a [Value],
) -> Result<std::borrow::Cow<'a, [Value]>> {
    if params.len() < types.len() {
        return Err(Error::InvalidQuery {
            message: format!(
                "the statement has {} parameters, {} values were given",
                types.len(),
                params.len()
            ),
        });
    }
    let admitted = |(v, dt): (&Value, &DataType)| *v == Value::Null || dt.admits(v);
    if params.iter().zip(types).all(admitted) {
        return Ok(std::borrow::Cow::Borrowed(params));
    }
    params
        .iter()
        .zip(types.iter().map(Some).chain(std::iter::repeat(None)))
        .map(|(v, dt)| match dt {
            Some(dt) if *v != Value::Null && !dt.admits(v) => {
                CastRegistry::cast_scalar(v.clone(), *dt)
            }
            _ => Ok(v.clone()),
        })
        .collect::<Result<Vec<_>>>()
        .map(std::borrow::Cow::Owned)
}

impl Prepared {
    /// The type of each parameter `$1..=$n`.
    #[must_use]
    pub fn param_types(&self) -> &[DataType] {
        &self.params
    }

    /// The output columns.
    #[must_use]
    pub fn columns(&self) -> &[(String, DataType)] {
        &self.columns
    }

    /// Whether the statement reads the statement time (`now()`, `CURRENT_TIMESTAMP`,
    /// `CURRENT_DATE`).
    #[must_use]
    pub fn reads_clock(&self) -> bool {
        self.calls.clock
    }

    /// Whether the statement calls a function that reads the system catalog
    /// ([`funcs::CATALOG_FUNCTIONS`]), which the context's catalog functions answer.
    #[must_use]
    pub fn calls_catalog(&self) -> bool {
        self.calls.catalog
    }

    /// Whether a `LIMIT` or `OFFSET` applies without `ORDER BY`, so which rows it returns is
    /// left open.
    #[must_use]
    pub fn limit_without_order(&self) -> bool {
        self.plan.limit_without_order()
    }

    /// The base tables the statement reads.
    pub fn tables(&self) -> impl Iterator<Item = rizzdb_core::TableId> + '_ {
        self.plan.tables()
    }

    /// The parameter values as values of the parameter types.
    ///
    /// # Errors
    ///
    /// Too few values, or a value that does not cast to its parameter's type.
    pub fn bind_params(&self, params: &[Value]) -> Result<Vec<Value>> {
        bind_param_values(&self.params, params).map(std::borrow::Cow::into_owned)
    }

    /// The `EXPLAIN` text of the statement run with `params` (ADR-0086), and its first table
    /// read's line (what the statement's stats name). Subqueries the plan
    /// runs once are run for it.
    ///
    /// # Errors
    ///
    /// A parameter of the wrong type; a subquery's error.
    pub fn explain(
        &self,
        params: &[Value],
        ctx: &QueryCtx,
        storage: &dyn Storage,
    ) -> Result<(String, String)> {
        let env = Env {
            params,
            rc: ctx,
            catalog_funcs: ctx.catalog_funcs().map(|f| f as &expr::CatalogFuncs),
        };
        let names: Vec<String> = self.columns.iter().map(|(n, _)| n.clone()).collect();
        let mut out = explain::Lines::default();
        self.plan.explain(&env, storage, Some(&names), &mut out)?;
        Ok((out.text(), out.read_line()))
    }

    /// Runs the statement with `params` (as [`Prepared::bind_params`] returns them) over
    /// `storage`, streaming its output.
    ///
    /// # Errors
    ///
    /// The statement's error before its first batch; later errors come as items.
    pub fn execute<'a>(
        &'a self,
        params: &'a [Value],
        ctx: &'a QueryCtx,
        storage: &'a dyn Storage,
    ) -> Result<Output<'a>> {
        let env = Env {
            params,
            rc: ctx,
            catalog_funcs: ctx.catalog_funcs().map(|f| f as &expr::CatalogFuncs),
        };
        self.plan.run(env, storage)
    }

    /// Runs the statement and collects its output, the collected rows held against the
    /// context's memory limit until it returns.
    ///
    /// # Errors
    ///
    /// The statement's error; `MemoryBudgetExceeded` when the output passes the limit.
    pub fn execute_all(
        &self,
        params: &[Value],
        ctx: &QueryCtx,
        storage: &dyn Storage,
    ) -> Result<ResultSet> {
        let params = bind_param_values(&self.params, params)?;
        let mut held = rizzdb_core::ctx::Reservation::new(ctx);
        let mut batches = Vec::new();
        for batch in self.execute(&params, ctx, storage)? {
            let batch = batch?;
            held.grow(rizzdb_core::query_memory::columns_bytes(
                batch.columns(),
                batch.len(),
            ))?;
            batches.push(batch);
        }
        Ok(ResultSet::new(self.columns.clone(), batches))
    }
}

#[cfg(test)]
mod tests;
