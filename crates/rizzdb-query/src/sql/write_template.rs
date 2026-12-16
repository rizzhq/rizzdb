//! Plan reuse across unprepared writes that differ only in literals (ADR-0079): the literals an
//! `UPDATE` or `DELETE` compares a column with in its `WHERE` conjunctions, and the literals it
//! assigns to columns, become parameters after the statement's own, and the write is planned
//! once per shape. A shape is kept only when binding gives each such parameter its literal's
//! own type, so that the plan reads the value as the literal would have been read; otherwise
//! the statement is bound with its literals, as before.

use std::sync::{Arc, Mutex, OnceLock};

use rizzdb_core::{CatalogVersion, DataType, Result, Value};
use rizzdb_exec::PreparedWrite;
use rizzdb_sql::ast::{SqlExpr, SqlUpdateExpr};

use super::{Statement, pg_catalog};
use crate::reader::ReaderCatalog;

/// Shapes kept.
const ENTRIES: usize = 256;

struct Entry {
    version: CatalogVersion,
    shape: Statement,
    types: Vec<DataType>,
    /// `None`: the shape binds a parameter to another type than its literal's.
    plan: Option<Arc<PreparedWrite>>,
}

fn shapes() -> &'static Mutex<Vec<Entry>> {
    static SHAPES: OnceLock<Mutex<Vec<Entry>>> = OnceLock::new();
    // lock: leaf (held only to find or add a shape; planning runs outside it)
    SHAPES.get_or_init(|| Mutex::new(Vec::new()))
}

/// A shared plan and the parameters to run it with.
pub(super) type Shaped = (Arc<PreparedWrite>, Vec<Value>);

/// The plan of the write `stmt`'s shape and the parameters to run it with (`params`, then its
/// literals), or `None` when the write has no such literals or its shape does not keep them
/// as parameters. `hint` gives a parameter value's type hint, `admit` whether a plan may run.
pub(super) fn plan(
    txn: &rizzdb_txn::Txn<'_>,
    stmt: &Statement,
    params: &[Value],
    version: CatalogVersion,
    hint: impl Fn(&Value) -> Option<DataType>,
    admit: impl Fn(&PreparedWrite) -> bool,
) -> Option<Shaped> {
    let (shape, literals) = holes(stmt, params.len())?;
    let types: Vec<DataType> = params
        .iter()
        .chain(&literals)
        .map(|v| DataType::of_literal(v).unwrap_or(DataType::Text))
        .collect();
    let found = {
        let shapes = shapes().lock().ok()?;
        shapes
            .iter()
            .find(|e| e.version == version && e.types == types && e.shape == shape)
            .map(|e| e.plan.clone())
    };
    let plan = match found {
        Some(plan) => plan,
        None => {
            let hints: Vec<_> = params.iter().chain(&literals).map(&hint).collect();
            let plan = planned(txn, &shape, &hints, &types[params.len()..])
                .ok()
                .flatten()
                .map(Arc::new);
            if let Ok(mut shapes) = shapes().lock() {
                if shapes.len() >= ENTRIES {
                    shapes.remove(0);
                }
                shapes.push(Entry {
                    version,
                    shape,
                    types,
                    plan: plan.clone(),
                });
            }
            plan
        }
    }
    .filter(|p| admit(p))?;
    let mut all = Vec::with_capacity(params.len() + literals.len());
    all.extend_from_slice(params);
    all.extend(literals);
    Some((plan, all))
}

/// The plan of `shape`, `None` unless binding types its last `literals.len()` parameters as
/// `literals`.
fn planned(
    txn: &rizzdb_txn::Txn<'_>,
    shape: &Statement,
    hints: &[Option<DataType>],
    literals: &[DataType],
) -> Result<Option<PreparedWrite>> {
    let cat = pg_catalog::CatalogReader::new(txn);
    let parsed = rizzdb_sql::Parsed::from_ast(shape.clone(), hints.len());
    let bound = rizzdb_sql::bind(&parsed, &ReaderCatalog(&cat), hints)?;
    let types = match &bound {
        rizzdb_sql::BoundStatement::Update(u) => &u.params,
        rizzdb_sql::BoundStatement::Delete(d) => &d.params,
        _ => return Ok(None),
    };
    if types.len() != hints.len() || !types[hints.len() - literals.len()..].eq(literals) {
        return Ok(None);
    }
    rizzdb_exec::prepare_write(bound, txn)
}

/// `stmt` with its column-comparison and assigned literals replaced by parameters numbered
/// after `first`, and those literals in order; `None` when it has none.
fn holes(stmt: &Statement, first: usize) -> Option<(Statement, Vec<Value>)> {
    if !matches!(stmt, Statement::Update { .. } | Statement::Delete { .. }) {
        return None;
    }
    let mut shape = stmt.clone();
    let mut literals = Vec::new();
    let mut take = |e: &mut SqlExpr| {
        if let SqlExpr::Literal(v) = e
            && matches!(v, Value::Int64(_) | Value::Text(_) | Value::Bool(_))
        {
            literals.push(std::mem::replace(v, Value::Null));
            *e = SqlExpr::Param(first + literals.len());
        }
    };
    match &mut shape {
        Statement::Update {
            assignments,
            filter,
            ..
        } => {
            for (_, a) in assignments.iter_mut() {
                if let SqlUpdateExpr::Expr(e) = a {
                    take(e);
                }
            }
            if let Some(f) = filter {
                comparisons(f, &mut take);
            }
        }
        Statement::Delete {
            filter: Some(f), ..
        } => comparisons(f, &mut take),
        _ => {}
    }
    (!literals.is_empty()).then_some((shape, literals))
}

/// Calls `take` on each literal compared with a column in the conjunctions and disjunctions of
/// `e`.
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
