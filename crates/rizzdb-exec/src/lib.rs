//! The query engine (ADR-0079): a bound statement of `rizzdb-sql` becomes a logical plan, an
//! optimized plan and push pipelines of operators (ADR-0078) that stream rows.
//!
//! It is built beside the old engine (`rizzdb-query`) in slices; a statement shape no slice
//! covers yet prepares to `None`, and the old engine runs it. Under `rizzdb-query`'s `testing`
//! feature every covered statement runs through both engines and their results are compared
//! (the old-versus-new differential).

pub mod expr;
pub mod funcs;
mod regex;

use rizzdb_core::result::ResultSet;
use rizzdb_core::semantics::CastRegistry;
use rizzdb_core::{DataType, Error, Result, Value};
use rizzdb_sql::{BoundQuery, BoundSelect, BoundStatement, TypedExpr};

/// A statement prepared for execution: its plan, reusable with any parameter values of its
/// parameter types.
#[derive(Clone, Debug)]
pub struct Prepared {
    params: Vec<DataType>,
    plan: Plan,
}

#[derive(Clone, Debug)]
enum Plan {
    /// One row of constant expressions (`SELECT` without `FROM`).
    Row {
        columns: Vec<(String, DataType)>,
        exprs: Vec<TypedExpr>,
    },
}

/// Prepares `stmt`, or `None` when its shape is not covered yet.
pub fn prepare(stmt: &BoundStatement) -> Result<Option<Prepared>> {
    let BoundStatement::Query(q) = stmt else {
        return Ok(None);
    };
    Ok(plan_query(q).map(|plan| Prepared {
        params: q.params.clone(),
        plan,
    }))
}

fn plan_query(q: &BoundQuery) -> Option<Plan> {
    let s = &q.select;
    if !is_single_row(s) {
        return None;
    }
    let exprs: Vec<TypedExpr> = s.projections.iter().map(|p| p.expr.clone()).collect();
    exprs.iter().all(is_constant).then(|| Plan::Row {
        columns: q.columns.clone(),
        exprs,
    })
}

/// A `SELECT` of one row: no relation, filter, grouping, ordering, limit or set operation.
fn is_single_row(s: &BoundSelect) -> bool {
    s.from.is_none()
        && s.joins.is_empty()
        && s.ctes.is_empty()
        && s.filter.is_none()
        && s.group_by.is_empty()
        && s.having.is_none()
        && s.order_by.is_empty()
        && s.limit.is_none()
        && s.offset.is_none()
        && s.limit_expr.is_none()
        && s.offset_expr.is_none()
        && s.unions.is_empty()
        && !s.distinct
}

/// The expressions the evaluator covers so far: constants and parameters.
fn is_constant(e: &TypedExpr) -> bool {
    matches!(e, TypedExpr::Literal(..) | TypedExpr::Param { .. })
}

impl Prepared {
    /// The type of each parameter `$1..=$n`.
    #[must_use]
    pub fn param_types(&self) -> &[DataType] {
        &self.params
    }

    /// Runs the statement with `params`, one value per parameter.
    pub fn execute(&self, params: &[Value]) -> Result<ResultSet> {
        if params.len() < self.params.len() {
            return Err(Error::InvalidQuery {
                message: format!(
                    "the statement has {} parameters, {} values were given",
                    self.params.len(),
                    params.len()
                ),
            });
        }
        match &self.plan {
            Plan::Row { columns, exprs } => {
                let row = exprs
                    .iter()
                    .zip(columns)
                    .map(|(e, (_, dt))| eval_constant(e, *dt, params))
                    .collect::<Result<Vec<_>>>()?;
                Ok(ResultSet::from_rows(columns.clone(), vec![row]))
            }
        }
    }
}

/// A constant or a parameter, as a value of `dt`, the type the binder gave it.
fn eval_constant(e: &TypedExpr, dt: DataType, params: &[Value]) -> Result<Value> {
    let v = match e {
        TypedExpr::Literal(v, _) => v.clone(),
        TypedExpr::Param { index, .. } => params[index - 1].clone(),
        other => {
            return Err(Error::InvalidQuery {
                message: format!("not a constant: {other:?}"),
            });
        }
    };
    if v == Value::Null || dt.admits(&v) {
        Ok(v)
    } else {
        CastRegistry::cast_scalar(v, dt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rizzdb_sql::ir::EmptyCatalog;

    fn prepared(sql: &str, hints: &[Option<DataType>]) -> Option<Prepared> {
        let bound =
            rizzdb_sql::bind(&rizzdb_sql::parse(sql).unwrap(), &EmptyCatalog, hints).unwrap();
        prepare(&bound).unwrap()
    }

    #[test]
    fn a_row_of_constants_and_parameters() {
        let p = prepared("SELECT 1, 'a', NULL, $1, $2", &[Some(DataType::Int64)]).unwrap();
        assert_eq!(p.param_types(), &[DataType::Int64, DataType::Text]);
        let rs = p
            .execute(&[Value::Int64(7), Value::Text("x".into())])
            .unwrap();
        assert_eq!(
            rs.to_rows(),
            vec![vec![
                Value::Int64(1),
                Value::Text("a".into()),
                Value::Null,
                Value::Int64(7),
                Value::Text("x".into()),
            ]]
        );
        // A parameter's text is read as its type, as a client's text-format value is.
        let rs = p.execute(&[Value::Text("8".into()), Value::Null]).unwrap();
        assert_eq!(rs.to_rows()[0][3], Value::Int64(8));
        assert!(p.execute(&[Value::Text("x".into()), Value::Null]).is_err());
        assert!(p.execute(&[]).is_err());
    }

    #[test]
    fn uncovered_shapes_prepare_to_none() {
        assert!(prepared("SELECT 1 + 2", &[]).is_none());
        assert!(prepared("SELECT 1 UNION SELECT 2", &[]).is_none());
        assert!(prepared("SELECT 1 LIMIT 1", &[]).is_none());
        let begin = rizzdb_sql::bind(&rizzdb_sql::parse("BEGIN").unwrap(), &EmptyCatalog, &[]);
        assert!(prepare(&begin.unwrap()).unwrap().is_none());
    }
}
