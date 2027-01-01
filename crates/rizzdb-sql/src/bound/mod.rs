//! Parse once, bind once: the bound statement the execution layer consumes (ADR-0079).
//!
//! [`parse`] turns SQL text into an opaque [`Parsed`]; [`bind`] turns it into a
//! [`BoundStatement`] against a catalog and the parameter types a client declared. A bound
//! query keeps its parameters as [`crate::TypedExpr::Param`] nodes, so a prepared statement is bound
//! once and executed with any values of its parameter types, and every node carries a concrete
//! type ([`check_final_types`]): execution never repairs a type from the values it meets
//! (target architecture principles 1 and 2).

#[cfg(not(feature = "std"))]
use crate::alloc_prelude::{Box, String, ToOwned, Vec, vec};

use rizzdb_core::{DataType, Result, Value};

use crate::coercion::bind_and_coerce_select;
use crate::ir::{BindMode, BoundSelect};
use crate::parser::Statement;
use crate::{CatalogLookup, Limit};

mod dml;
mod finalize;
#[cfg(test)]
mod tests;
mod view;

pub use dml::{
    BoundAssign, BoundConflictTarget, BoundDelete, BoundInsert, BoundInsertSource,
    BoundMultiAssign, BoundOnConflict, BoundUpdate,
};
pub use finalize::check_final_types;
pub(crate) use finalize::finalize_expr;
pub use view::bind_view_definition;

use dml::{bind_delete, bind_insert, bind_update};
use finalize::finalize_select;

/// A parsed SQL statement. Its syntax tree is private to `rizzdb-sql`; [`bind`] is the only way
/// to an executable form.
#[derive(Clone, Debug, PartialEq)]
pub struct Parsed {
    stmt: Statement,
    param_count: usize,
}

/// What a statement does, without its syntax tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StatementKind {
    /// `SELECT` (with `WITH`, `UNION` and `VALUES` forms).
    Query,
    /// `EXPLAIN [ANALYZE | LOGICAL] ...`.
    Explain,
    /// `INSERT`.
    Insert,
    /// `UPDATE`.
    Update,
    /// `DELETE`.
    Delete,
    /// `BEGIN` / `START TRANSACTION`.
    Begin,
    /// `COMMIT` / `END`.
    Commit,
    /// `ROLLBACK` / `ABORT`.
    Rollback,
    /// `SAVEPOINT name`.
    Savepoint(String),
    /// `RELEASE [SAVEPOINT] name`.
    ReleaseSavepoint(String),
    /// `ROLLBACK TO [SAVEPOINT] name`.
    RollbackToSavepoint(String),
    /// DDL and maintenance statements (`CREATE`, `DROP`, `ALTER`, `TRUNCATE`, `CHECKPOINT`, ...).
    Utility,
}

/// Parses one SQL statement (a trailing `;` is optional).
pub fn parse(sql: &str) -> Result<Parsed> {
    parse_with_token_limit(sql, Limit::Tokens.max())
}

/// [`parse`] with tokenization capped at `max_tokens` (at most [`Limit::Tokens`]).
pub fn parse_with_token_limit(sql: &str, max_tokens: usize) -> Result<Parsed> {
    let (stmt, param_count) = crate::parser::parse_sql_counting_params(sql, max_tokens)?;
    Ok(Parsed { stmt, param_count })
}

impl Parsed {
    /// The highest positional parameter `$n` the statement references (0 for none).
    #[must_use]
    pub fn param_count(&self) -> usize {
        self.param_count
    }

    /// What the statement does.
    #[must_use]
    pub fn kind(&self) -> StatementKind {
        match &self.stmt {
            Statement::Select(_) => StatementKind::Query,
            Statement::Explain { .. } => StatementKind::Explain,
            Statement::Insert { .. } => StatementKind::Insert,
            Statement::Update { .. } => StatementKind::Update,
            Statement::Delete { .. } => StatementKind::Delete,
            Statement::Begin { .. } => StatementKind::Begin,
            Statement::Commit => StatementKind::Commit,
            Statement::Rollback => StatementKind::Rollback,
            Statement::Savepoint { name } => StatementKind::Savepoint(name.clone()),
            Statement::ReleaseSavepoint { name } => StatementKind::ReleaseSavepoint(name.clone()),
            Statement::RollbackToSavepoint { name } => {
                StatementKind::RollbackToSavepoint(name.clone())
            }
            Statement::Utility(_) => StatementKind::Utility,
        }
    }

    /// For `BEGIN` / `START TRANSACTION`: explicit `READ ONLY` (`Some(true)`), `READ WRITE`
    /// (`Some(false)`), or `None` (inherit `default_transaction_read_only`).
    #[must_use]
    pub fn begin_read_only(&self) -> Option<bool> {
        match &self.stmt {
            Statement::Begin { read_only } => *read_only,
            _ => None,
        }
    }

    /// Whether executing the statement returns rows (`SELECT`, `EXPLAIN`, DML with `RETURNING`).
    #[must_use]
    pub fn returns_rows(&self) -> bool {
        match &self.stmt {
            Statement::Select(_) | Statement::Explain { .. } => true,
            Statement::Insert { returning, .. }
            | Statement::Update { returning, .. }
            | Statement::Delete { returning, .. } => returning.is_some(),
            _ => false,
        }
    }

    /// Whether executing this statement may acquire row locks (`SELECT ... FOR UPDATE/SHARE`,
    /// including nested CTEs, derived tables, subqueries, set-operation branches, and
    /// `EXPLAIN ANALYZE` wrapping any locking query).
    #[must_use]
    pub fn is_locking_select(&self) -> bool {
        match &self.stmt {
            Statement::Select(s) => select_has_locking(s),
            Statement::Explain {
                analyze: true,
                query,
                ..
            } => select_has_locking(query),
            _ => false,
        }
    }

    pub(crate) fn stmt(&self) -> &Statement {
        &self.stmt
    }

    /// The catalog statement, for DDL and maintenance.
    #[must_use]
    pub fn utility(&self) -> Option<&crate::utility::Utility> {
        match &self.stmt {
            Statement::Utility(u) => Some(u),
            _ => None,
        }
    }

    /// For `EXPLAIN [ANALYZE]`: whether it is `ANALYZE`, and the explained query.
    #[must_use]
    pub fn explained(&self) -> Option<(bool, Self)> {
        match &self.stmt {
            Statement::Explain { analyze, query, .. } => Some((
                *analyze,
                Self {
                    stmt: Statement::Select(query.clone()),
                    param_count: self.param_count,
                },
            )),
            _ => None,
        }
    }

    /// This statement bound with `param_count` parameters (the values a caller passes, which
    /// may be more than it references).
    #[must_use]
    pub fn with_param_count(&self, param_count: usize) -> Self {
        Self {
            stmt: self.stmt.clone(),
            param_count,
        }
    }

    /// A conservative estimate of the heap bytes this statement holds, for memory budgets.
    #[must_use]
    pub fn estimated_bytes(&self) -> usize {
        core::mem::size_of::<Self>()
            .saturating_add(crate::estimate::estimate_stmt_bytes(&self.stmt))
    }

    /// For an `UPDATE` or `DELETE`: the statement with the integer, text and boolean literals it
    /// assigns to columns, or compares columns with in the conjunctions and disjunctions of its
    /// `WHERE`, replaced by parameters numbered after its `param_count`, and those literals in
    /// order. `None` when it has none. Writes that differ only in those literals share this
    /// shape (ADR-0079).
    #[must_use]
    pub fn literals_as_params(&self) -> Option<(Self, Vec<Value>)> {
        use crate::parser::{SqlExpr, SqlUpdateExpr};
        // recursion-bounded: parsed WHERE expression height is bounded by Limit::TreeDepth (docs/internals/sql-and-types.md)
        fn comparisons(e: &mut SqlExpr, take: &mut impl FnMut(&mut SqlExpr)) {
            match e {
                SqlExpr::And(a, b) | SqlExpr::Or(a, b) => {
                    comparisons(a, take);
                    comparisons(b, take);
                }
                SqlExpr::Not(a) => comparisons(a, take),
                SqlExpr::Cmp(_, a, b) => match (&**a, &**b) {
                    (SqlExpr::Column(_), SqlExpr::Literal(_)) => take(b),
                    (SqlExpr::Literal(_), SqlExpr::Column(_)) => take(a),
                    _ => {}
                },
                _ => {}
            }
        }
        if !matches!(
            self.stmt,
            Statement::Update { .. } | Statement::Delete { .. }
        ) {
            return None;
        }
        let first = self.param_count;
        let mut stmt = self.stmt.clone();
        let mut literals = Vec::new();
        let mut take = |e: &mut SqlExpr| {
            if let SqlExpr::Literal(v) = e
                && matches!(
                    v,
                    Value::Int16(_)
                        | Value::Int32(_)
                        | Value::Int64(_)
                        | Value::Text(_)
                        | Value::Bool(_)
                )
            {
                literals.push(core::mem::replace(v, Value::Null));
                *e = SqlExpr::Param(first + literals.len());
            }
        };
        match &mut stmt {
            Statement::Update {
                ctes,
                from,
                assignments,
                filter,
                ..
            } => {
                if !ctes.is_empty()
                    || from.is_some()
                    || assignments
                        .iter()
                        .any(|a| !matches!(a, crate::parser::SqlUpdateAssignment::Single(_, _)))
                {
                    return None;
                }
                for a in assignments.iter_mut() {
                    if let crate::parser::SqlUpdateAssignment::Single(_, SqlUpdateExpr::Expr(e)) = a
                    {
                        take(e);
                    }
                }
                if let Some(f) = filter {
                    comparisons(f, &mut take);
                }
            }
            Statement::Delete {
                ctes,
                using,
                filter,
                ..
            } => {
                if !ctes.is_empty() || using.is_some() {
                    return None;
                }
                if let Some(f) = filter {
                    comparisons(f, &mut take);
                }
            }
            _ => {}
        }
        let param_count = first + literals.len();
        (!literals.is_empty()).then_some((Self { stmt, param_count }, literals))
    }
}

/// A statement bound against a catalog: names resolved to slots, every type final.
#[derive(Clone, Debug)]
pub enum BoundStatement {
    /// A `SELECT`.
    Query(Box<BoundQuery>),
    /// A `DELETE`.
    Delete(Box<BoundDelete>),
    /// An `UPDATE`.
    Update(Box<BoundUpdate>),
    /// An `INSERT`.
    Insert(Box<BoundInsert>),
    /// A statement without a bound form yet; the engine runs it from its kind.
    Other(StatementKind),
}

/// A bound `SELECT`.
#[derive(Clone, Debug)]
pub struct BoundQuery {
    /// The coerced query; parameters are [`crate::TypedExpr::Param`] nodes.
    pub select: BoundSelect,
    /// The type of each parameter `$1..=$n`.
    pub params: Vec<DataType>,
    /// The output columns: the statement's description.
    pub columns: Vec<(String, DataType)>,
}

/// Binds `parsed` against `catalog`. `param_hints[i]` is the declared type of `$i+1` (`None`
/// when the client left it to the server); a parameter no hint and no context types is `Text`.
pub fn bind(
    parsed: &Parsed,
    catalog: &impl CatalogLookup,
    param_hints: &[Option<DataType>],
) -> Result<BoundStatement> {
    let select = match &parsed.stmt {
        Statement::Select(select) => select,
        Statement::Delete {
            ctes,
            recursive,
            table,
            alias,
            using,
            filter,
            returning,
        } => {
            return bind_delete(
                parsed,
                catalog,
                param_hints,
                ctes,
                *recursive,
                table,
                alias.as_deref(),
                using.as_ref(),
                filter.as_ref(),
                returning.as_deref(),
            );
        }
        Statement::Update {
            ctes,
            recursive,
            table,
            alias,
            assignments,
            from,
            filter,
            returning,
        } => {
            return bind_update(
                parsed,
                catalog,
                param_hints,
                ctes,
                *recursive,
                table,
                alias.as_deref(),
                assignments,
                from.as_ref(),
                filter.as_ref(),
                returning.as_deref(),
            );
        }
        Statement::Insert {
            table,
            columns,
            overriding,
            source,
            on_conflict,
            returning,
        } => {
            return bind_insert(
                parsed,
                catalog,
                param_hints,
                table,
                columns.as_deref(),
                *overriding,
                source,
                on_conflict.as_ref(),
                returning.as_deref(),
            );
        }
        _ => return Ok(BoundStatement::Other(parsed.kind())),
    };
    Ok(BoundStatement::Query(Box::new(bind_select_query(
        select,
        parsed.param_count,
        catalog,
        param_hints,
    )?)))
}

pub(super) fn alloc_param_slots(
    param_count: usize,
    param_hints: &[Option<DataType>],
) -> Result<Vec<Option<DataType>>> {
    let n = param_count.max(param_hints.len());
    Limit::ParamIndex.check(n, || "statement".to_owned())?;
    let mut params: Vec<Option<DataType>> = vec![None; n.min(Limit::ParamIndex.max())];
    params[..param_hints.len()].copy_from_slice(param_hints);
    Ok(params)
}

/// Binds, coerces, and finalizes a `SELECT` statement (shared by [`bind`] and `DESCRIBE` on
/// `EXPLAIN`).
pub(crate) fn bind_select_query(
    select: &crate::parser::SelectStmt,
    param_count: usize,
    catalog: &impl CatalogLookup,
    param_hints: &[Option<DataType>],
) -> Result<BoundQuery> {
    let mut params = alloc_param_slots(param_count, param_hints)?;
    let mut bound = bind_and_coerce_select(catalog, select, BindMode::Strict, &mut params)?;
    if !params.is_empty() {
        // A parameter typed by a later occurrence was bound untyped at its earlier ones, and so
        // were the nodes above them: bind again with every parameter's type known.
        for p in &mut params {
            p.get_or_insert(DataType::Text);
        }
        bound = bind_and_coerce_select(catalog, select, BindMode::Strict, &mut params)?;
    }
    finalize_select(&mut bound);
    check_final_types(&bound)?;
    let params = params
        .into_iter()
        .map(|p| p.unwrap_or(DataType::Text))
        .collect();
    Ok(BoundQuery {
        columns: bound.output_schema.clone(),
        params,
        select: bound,
    })
}

// recursion-bounded: parsed SelectStmt nesting is bounded by parser Limit::ExprDepth / DepthBudget
fn select_has_locking(s: &crate::parser::SelectStmt) -> bool {
    if !s.locking.is_empty() {
        return true;
    }
    if s.ctes.iter().any(|c| select_has_locking(&c.query)) {
        return true;
    }
    if s.from.as_ref().is_some_and(table_ref_has_locking) {
        return true;
    }
    if s.joins
        .iter()
        .any(|j| table_ref_has_locking(&j.table) || j.on.as_ref().is_some_and(expr_has_locking))
    {
        return true;
    }
    if s.items.iter().any(|item| match item {
        crate::parser::SelectItem::Expr { expr, .. } => expr_has_locking(expr),
        _ => false,
    }) {
        return true;
    }
    if s.filter.as_ref().is_some_and(expr_has_locking)
        || s.group_by.iter().any(expr_has_locking)
        || s.having.as_ref().is_some_and(expr_has_locking)
        || s.distinct_on.iter().any(expr_has_locking)
        || s.windows.iter().any(|(_, w)| window_spec_has_locking(w))
        || s.order_by.iter().any(|o| match &o.target {
            crate::parser::OrderTarget::Expr(e) => expr_has_locking(e),
            _ => false,
        })
        || s.limit_expr.as_deref().is_some_and(expr_has_locking)
        || s.offset_expr.as_deref().is_some_and(expr_has_locking)
    {
        return true;
    }
    s.unions.iter().any(|(_, _, arm)| select_has_locking(arm))
}

fn table_ref_has_locking(tr: &crate::parser::TableRef) -> bool {
    tr.subquery.as_deref().is_some_and(select_has_locking)
        || tr
            .table_func
            .as_ref()
            .is_some_and(|(_, args)| args.iter().any(expr_has_locking))
}

// recursion-bounded: parsed SqlWindowSpec nesting is bounded by parser Limit::ExprDepth / DepthBudget
fn window_spec_has_locking(w: &crate::parser::SqlWindowSpec) -> bool {
    w.partition_by.iter().any(expr_has_locking)
        || w.order_by.iter().any(|(e, _)| expr_has_locking(e))
        || w.frame.as_ref().is_some_and(|f| {
            let bound = |b: &crate::parser::SqlWindowFrameBound| match b {
                crate::parser::SqlWindowFrameBound::Preceding(e)
                | crate::parser::SqlWindowFrameBound::Following(e) => expr_has_locking(e),
                _ => false,
            };
            bound(&f.start) || bound(&f.end)
        })
}

// recursion-bounded: parsed SqlExpr height is bounded by parser Limit::TreeDepth / DepthBudget
fn expr_has_locking(e: &crate::parser::SqlExpr) -> bool {
    use crate::parser::{SqlExpr, SqlWindowOver};
    match e {
        SqlExpr::Column(_) | SqlExpr::Literal(_) | SqlExpr::Param(_) => false,
        SqlExpr::Agg {
            arg,
            delim,
            filter,
            order_by,
            ..
        } => {
            arg.as_deref().is_some_and(expr_has_locking)
                || delim.as_deref().is_some_and(expr_has_locking)
                || filter.as_deref().is_some_and(expr_has_locking)
                || order_by
                    .as_deref()
                    .is_some_and(|obs| obs.iter().any(|(e, _)| expr_has_locking(e)))
        }
        SqlExpr::Window(w) => {
            w.args.iter().any(expr_has_locking)
                || w.filter.as_deref().is_some_and(expr_has_locking)
                || match &w.over {
                    SqlWindowOver::Named(_) => false,
                    SqlWindowOver::Inline(spec) => window_spec_has_locking(spec),
                }
        }
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => expr_has_locking(a) || expr_has_locking(b),
        SqlExpr::Not(x)
        | SqlExpr::IsNull(x)
        | SqlExpr::IsNotNull(x)
        | SqlExpr::Neg(x)
        | SqlExpr::Cast { expr: x, .. } => expr_has_locking(x),
        SqlExpr::Row(elems) => elems.iter().any(expr_has_locking),
        SqlExpr::Like { expr, pattern, .. } => expr_has_locking(expr) || expr_has_locking(pattern),
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_some_and(expr_has_locking)
                || branches
                    .iter()
                    .any(|(w, t)| expr_has_locking(w) || expr_has_locking(t))
                || else_expr.as_deref().is_some_and(expr_has_locking)
        }
        SqlExpr::Func { args, .. } => args.iter().any(expr_has_locking),
        SqlExpr::InSubquery { expr, subquery, .. } => {
            expr_has_locking(expr) || select_has_locking(subquery)
        }
        SqlExpr::Exists { subquery, .. }
        | SqlExpr::ScalarSubquery(subquery)
        | SqlExpr::ArraySubquery(subquery) => select_has_locking(subquery),
    }
}
