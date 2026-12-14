//! Expressions over at most one table row — constants, `DEFAULT`, `CHECK`, `UPDATE SET`,
//! `RETURNING`, and `ON CONFLICT` over the existing and `EXCLUDED` rows. Each binds once per
//! statement through the SQL binder and `TypeCoercer` and evaluates as a bound `TypedExpr`
//! (`ADR-0062`), so it follows the same typing and coercion rules as `SELECT`.

use rizzdb_core::{ColumnId, DataType, Error, Result, Row, TableDef, Value};
use rizzdb_sql::{BindScope, ColRef, ScopeId, SqlExpr, TypeCoercer, TypedExpr};

use super::expr_eval::{collect_expr_cols, eval_typed_expr};
use super::live_col_ci;
use rizzdb_sql::grouping::contains_agg as expr_contains_agg;

/// Which row a bound input column reads.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    /// The target row (`UPDATE`, `CHECK`, `RETURNING`) or the existing row (`ON CONFLICT`).
    Target,
    /// The proposed row of `ON CONFLICT`, named `EXCLUDED`.
    Excluded,
}

/// The rows an expression may read.
pub(super) enum RowScope<'a> {
    /// No row: a column reference is an error.
    Constant,
    /// One row of `def`, optionally qualified by its table name.
    Table(&'a TableDef),
    /// The existing row of `def` and the proposed row qualified `EXCLUDED`.
    Conflict(&'a TableDef),
}

/// A bound, coerced expression and the row columns it reads, in slot order.
#[derive(Clone, Debug)]
pub(super) struct RowExpr {
    expr: TypedExpr,
    inputs: Vec<(bool, ColumnId)>,
}

fn not_allowed_column(c: &ColRef) -> Error {
    Error::InvalidQuery {
        message: format!("column reference {:?} is not allowed here", c.column),
    }
}

fn agg_not_allowed() -> Error {
    Error::InvalidQuery {
        message: "aggregate functions are not allowed here".to_owned(),
    }
}

impl RowExpr {
    /// Binds `expr` against `scope`.
    pub(super) fn bind(expr: &SqlExpr, scope: &RowScope<'_>) -> Result<Self> {
        Self::bind_with(expr, scope, &not_allowed_column, &agg_not_allowed)
    }

    /// [`Self::bind`] with the errors to raise for a column reference in a constant scope and
    /// for an aggregate call.
    pub(super) fn bind_with(
        expr: &SqlExpr,
        scope: &RowScope<'_>,
        constant_column: &dyn Fn(&ColRef) -> Error,
        aggregate: &dyn Fn() -> Error,
    ) -> Result<Self> {
        if expr_contains_agg(expr) {
            return Err(aggregate());
        }
        let mut refs = Vec::new();
        collect_expr_cols(expr, &mut refs);
        let mut target: Vec<ColumnId> = Vec::new();
        let mut excluded: Vec<ColumnId> = Vec::new();
        for c in &refs {
            let (def, side) = match scope {
                RowScope::Constant => return Err(constant_column(c)),
                RowScope::Table(def) => {
                    if let Some(t) = &c.table
                        && t != &def.name
                    {
                        return Err(Error::InvalidQuery {
                            message: format!(
                                "table qualifier {t:?} does not match target table {:?}",
                                def.name
                            ),
                        });
                    }
                    (*def, Side::Target)
                }
                RowScope::Conflict(def) => {
                    let side = match c.table.as_deref() {
                        Some("excluded") => Side::Excluded,
                        Some(t) if t != def.name => {
                            return Err(Error::InvalidQuery {
                                message: format!(
                                    "table qualifier {t:?} does not match target table {:?} or EXCLUDED",
                                    def.name
                                ),
                            });
                        }
                        _ => Side::Target,
                    };
                    (*def, side)
                }
            };
            let cid = live_col_ci(def, &c.column).ok_or_else(|| Error::UnknownColumnName {
                name: c.column.clone(),
            })?;
            let list = if side == Side::Target {
                &mut target
            } else {
                &mut excluded
            };
            if !list.contains(&cid) {
                list.push(cid);
            }
        }
        let bound_scope = match scope {
            RowScope::Constant => BindScope::new(ScopeId(0)),
            RowScope::Table(def) | RowScope::Conflict(def) => {
                let cols = |ids: &[ColumnId]| -> Vec<(String, DataType)> {
                    ids.iter()
                        .map(|c| {
                            let col = &def.columns[c.index()];
                            (col.name.clone(), col.data_type)
                        })
                        .collect()
                };
                let mut s = BindScope::new(ScopeId(0));
                s.push_item(Some(def.name.clone()), cols(&target))?;
                // `EXCLUDED` columns are reachable only qualified: an unqualified name is the
                // existing row's column.
                s.push_join(Some("excluded".to_owned()), cols(&excluded), true)?;
                s
            }
        };
        let bound = rizzdb_sql::bind_expr_in_scope(expr, &bound_scope)?;
        let inputs = target
            .into_iter()
            .map(|c| (false, c))
            .chain(excluded.into_iter().map(|c| (true, c)))
            .collect();
        Ok(Self {
            expr: TypeCoercer::coerce_expr(bound),
            inputs,
        })
    }

    /// Evaluates a constant expression.
    pub(super) fn eval_constant(&self) -> Result<Value> {
        debug_assert!(self.inputs.is_empty());
        eval_typed_expr(&self.expr, &[], &[])
    }

    /// Evaluates over `row` of `def` (and `excluded` for an `ON CONFLICT` scope).
    pub(super) fn eval_row(
        &self,
        def: &TableDef,
        row: &Row,
        excluded: Option<&Row>,
    ) -> Result<Value> {
        if self.inputs.is_empty() {
            return eval_typed_expr(&self.expr, &[], &[]);
        }
        let mut vals = Vec::with_capacity(self.inputs.len());
        for &(is_excluded, cid) in &self.inputs {
            let src = if is_excluded {
                excluded.ok_or_else(|| Error::InvalidQuery {
                    message: "EXCLUDED is only available in ON CONFLICT DO UPDATE".to_owned(),
                })?
            } else {
                row
            };
            vals.push(src.slot(def, cid).clone());
        }
        eval_typed_expr(&self.expr, &vals, &[])
    }
}

/// Binds and evaluates a constant expression (no column references, no aggregates).
pub(super) fn eval_constant_expr(expr: &SqlExpr) -> Result<Value> {
    RowExpr::bind(expr, &RowScope::Constant)?.eval_constant()
}
