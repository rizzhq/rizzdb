//! The query engine (ADR-0079): a bound statement of `rizzdb-sql` becomes a logical plan, an
//! optimized plan and push pipelines of operators (ADR-0078) that stream rows.
//!
//! It is built beside the old engine (`rizzdb-query`) in slices; a statement shape no slice
//! covers yet prepares to `None`, and the old engine runs it. Under `rizzdb-query`'s `testing`
//! feature every covered statement runs through both engines and their results are compared
//! (the old-versus-new differential).

mod access;
pub mod agg;
mod agg_collect;
mod agg_json;
mod agg_stats;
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
pub use fk::{
    check_fk_tuple, check_row as check_row_foreign_keys, display_name as fk_display_name,
};
mod fts;
pub use rizzdb_funcs as funcs;
mod join;
pub(crate) mod jsonb_selectivity;
#[doc(hidden)]
pub mod kernels;
mod keyset;
pub mod meter;
mod post_proj;
mod pre_agg_join;
mod project_set;
mod rules;
mod select;
mod set_op;
mod spill;
pub mod storage;
mod subquery;
#[doc(hidden)]
pub use subquery::CteSpool;
pub mod vector;
#[cfg(kani)]
mod verify_kani;
mod window;

use rizzdb_core::result::ResultSet;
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
    /// How many table scans add parameter ranges ([`expr::Env::scans`]).
    scans: usize,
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

/// Whether `expr` calls any function whose uppercase canonical name is listed in `names`.
#[must_use]
pub fn expr_calls_any(expr: &rizzdb_sql::TypedExpr, names: &[&str]) -> bool {
    select::calls_expr(expr, names)
}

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
    let Some(mut plan) = subquery::plan(&select, &q.columns) else {
        rules::uncovered_error(&select)?;
        return Ok(None);
    };
    let mut scans = 0;
    plan.number_scans(&mut scans);
    Ok(Some(Prepared {
        params: q.params.clone(),
        columns: q.columns.clone(),
        calls: Calls::of(|names| plan.calls(names)),
        plan,
        scans,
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
    /// How many table scans add parameter ranges ([`expr::Env::scans`]).
    scans: usize,
}

/// Prepares the write `stmt` against `writer`'s catalog, or `None` when it is not a write or
/// its shape is not covered yet.
///
/// # Errors
///
/// `InvalidQuery` for `ON CONFLICT` columns no unique constraint matches.
pub fn prepare_write(stmt: BoundStatement, writer: &dyn Writer) -> Result<Option<PreparedWrite>> {
    let mut prepared = match stmt {
        BoundStatement::Delete(mut d) => {
            decorrelate::decorrelate(&mut d.target);
            dml::plan_delete(&mut d, writer).map(|plan| PreparedWrite {
                params: std::mem::take(&mut d.params),
                calls: Calls::of(|names| plan.calls(names)),
                plan,
                scans: 0,
            })
        }
        BoundStatement::Update(mut u) => {
            decorrelate::decorrelate(&mut u.target);
            dml::plan_update(&mut u, writer).map(|plan| PreparedWrite {
                params: std::mem::take(&mut u.params),
                calls: Calls::of(|names| plan.calls(names)),
                plan,
                scans: 0,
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
                scans: 0,
            })
        }
        _ => None,
    };
    if let Some(p) = &mut prepared {
        p.plan.number_scans(&mut p.scans);
    }
    Ok(prepared)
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

    /// Whether executing this write can invoke parent-side foreign-key actions (`DELETE`,
    /// `UPDATE`, or `INSERT ... ON CONFLICT DO UPDATE`).
    #[must_use]
    pub fn may_trigger_parent_fk(&self) -> bool {
        self.plan.may_trigger_parent_fk()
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
        let params = bind_param_values(&self.params, params, ctx)?;
        let scans = scan_cells(self.scans);
        let env = Env {
            params: expr::EnvRef::Borrowed(&params),
            rc: ctx,
            catalog_funcs: ctx.catalog_funcs().map(|f| f as &expr::CatalogFuncs),
            scans: expr::EnvRef::Borrowed(&scans),
            cte_tables: None,
            init_plans: None,
        };
        self.plan.run(env, writer, capture)
    }
}

/// One empty filter cell per numbered scan.
pub(crate) fn scan_cells(n: usize) -> Box<[std::cell::OnceCell<storage::ScanFilters>]> {
    (0..n).map(|_| std::cell::OnceCell::new()).collect()
}

/// Parameter values of a statement's parameter types ([`Prepared::bind_params`]), with the
/// table scans' filters each execution makes from them.
#[derive(Debug)]
pub struct Params {
    values: Vec<Value>,
    scans: Box<[std::cell::OnceCell<storage::ScanFilters>]>,
}

impl Params {
    /// The values, `$1` first.
    #[must_use]
    pub fn values(&self) -> &[Value] {
        &self.values
    }
}

/// `params` as values of the parameter types `types`, using `rc`'s time zone and catalog enum
/// definitions when casting parameter values.
fn bind_param_values<'a>(
    types: &[DataType],
    params: &'a [Value],
    rc: &dyn rizzdb_core::ctx::Resources,
) -> Result<std::borrow::Cow<'a, [Value]>> {
    if params.len() < types.len() {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!(
                "the statement has {} parameters, {} values were given",
                types.len(),
                params.len()
            ),
        });
    }
    if params.iter().zip(types).all(|(v, dt)| dt.admits_param(v)) {
        return Ok(std::borrow::Cow::Borrowed(params));
    }
    let tz = rc.time_zone();
    let enum_lookup = |id: rizzdb_core::EnumTypeId| rc.enum_def(id);
    params
        .iter()
        .zip(types.iter().map(Some).chain(std::iter::repeat(None)))
        .map(|(v, dt)| match dt {
            Some(dt) if *v != Value::Null => {
                dt.bind_param_value_with_ctx(v.clone(), tz, &enum_lookup)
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

    /// The parameter values as values of the parameter types (UTC, no catalog enums).
    ///
    /// # Errors
    ///
    /// Too few values, or a value that does not cast to its parameter's type.
    pub fn bind_params(&self, params: &[Value]) -> Result<Params> {
        self.bind_params_with_ctx(params, &rizzdb_core::ctx::Unmetered { micros: 0 })
    }

    /// The parameter values as values of the parameter types using `rc`'s session time zone and
    /// catalog enum lookup.
    ///
    /// # Errors
    ///
    /// Too few values, or a value that does not cast to its parameter's type.
    pub fn bind_params_with_ctx(
        &self,
        params: &[Value],
        rc: &dyn rizzdb_core::ctx::Resources,
    ) -> Result<Params> {
        Ok(Params {
            values: bind_param_values(&self.params, params, rc)?.into_owned(),
            scans: scan_cells(self.scans),
        })
    }

    /// The `EXPLAIN` text of the statement run with `params` (docs/internals/query-execution.md), and its first table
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
        let bound = if params.is_empty() && !self.params.is_empty() {
            std::borrow::Cow::Borrowed(params)
        } else {
            bind_param_values(&self.params, params, ctx)?
        };
        let env = Env {
            params: expr::EnvRef::Borrowed(&bound),
            rc: ctx,
            catalog_funcs: ctx.catalog_funcs().map(|f| f as &expr::CatalogFuncs),
            scans: expr::EnvRef::Borrowed(&[]),
            cte_tables: None,
            init_plans: None,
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
        params: &'a Params,
        ctx: &'a QueryCtx,
        storage: &'a dyn Storage,
    ) -> Result<Output<'a>> {
        let env = Env {
            params: expr::EnvRef::Borrowed(&params.values),
            rc: ctx,
            catalog_funcs: ctx.catalog_funcs().map(|f| f as &expr::CatalogFuncs),
            scans: expr::EnvRef::Borrowed(&params.scans),
            cte_tables: None,
            init_plans: None,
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
        let params = self.bind_params_with_ctx(params, ctx)?;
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
