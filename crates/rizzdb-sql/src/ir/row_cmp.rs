//! Row constructor comparisons, composite `IS [NOT] NULL` / `IS [NOT] DISTINCT FROM`,
//! row `BETWEEN`, and multi-column `IN` / `NOT IN` (value list & subquery) binding.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use rizzdb_core::ast::CmpOp;
use rizzdb_core::{BinaryTypeCoercer, DataType, Error, QueryErrorKind, Result, Value};

use super::*;

fn balanced_typed(
    items: Vec<TypedExpr>,
    combine: fn(Box<TypedExpr>, Box<TypedExpr>) -> TypedExpr,
) -> TypedExpr {
    debug_assert!(!items.is_empty());
    let mut layer = items;
    while layer.len() > 1 {
        let mut next = Vec::with_capacity(layer.len().div_ceil(2));
        let mut it = layer.into_iter();
        while let Some(a) = it.next() {
            if let Some(b) = it.next() {
                next.push(combine(Box::new(a), Box::new(b)));
            } else {
                next.push(a);
            }
        }
        layer = next;
    }
    layer.pop().expect("non-empty row comparison list")
}

fn check_ordered_row_elem(lhs: &TypedExpr, rhs: &TypedExpr, ordered: bool) -> Result<()> {
    check_ordered_json_cmp(lhs, rhs, ordered)?;
    if ordered
        && (matches!(
            lhs.data_type(),
            Some(DataType::Array(rizzdb_core::ArrayElemType::Json))
        ) || matches!(
            rhs.data_type(),
            Some(DataType::Array(rizzdb_core::ArrayElemType::Json))
        ))
    {
        return Err(invalid("Json[] supports only = and <>"));
    }
    Ok(())
}

fn prepare_row_pair(
    lhs: &mut TypedExpr,
    rhs: &mut TypedExpr,
    op_label: &str,
    ordered: bool,
    params: &mut [Option<DataType>],
    catalog: &impl CatalogLookup,
) -> Result<()> {
    propagate_binary_param_types(lhs, rhs, params);
    coerce_untyped_cmp_pair(lhs, rhs, catalog)?;
    check_comparable_pair(lhs, rhs, op_label)?;
    check_ordered_row_elem(lhs, rhs, ordered)
}

fn row_scalar_op_err(op_label: &str, other: &TypedExpr, row_on_left: bool) -> Error {
    let other_ty = other
        .describe_data_type()
        .map_or("unknown", DataType::pg_type_name);
    let msg = if row_on_left {
        format!("operator does not exist: record {op_label} {other_ty}")
    } else {
        format!("operator does not exist: {other_ty} {op_label} record")
    };
    Error::query_error(QueryErrorKind::UndefinedFunction, msg)
}

fn reject_row_srf(elems: &[TypedExpr]) -> Result<()> {
    if elems.iter().any(contains_srf) {
        return Err(Error::query_error(
            QueryErrorKind::DatatypeMismatch,
            "row comparison operator must not return a set",
        ));
    }
    Ok(())
}

impl<'a, C: CatalogLookup> SqlBinder<'a, C> {
    fn bind_row_elements(
        &mut self,
        elems: &[SqlExpr],
        params: &mut [Option<DataType>],
    ) -> Result<Vec<TypedExpr>> {
        let mut out = Vec::with_capacity(elems.len());
        for e in elems {
            out.push(self.bind_expr_inner(e, params)?);
        }
        Ok(out)
    }

    #[inline(never)]
    pub(super) fn bind_row_cmp(
        &mut self,
        op: CmpOp,
        a: &SqlExpr,
        b: &SqlExpr,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        let op_str = match op {
            CmpOp::Eq => "=",
            CmpOp::Ne => "<>",
            CmpOp::Lt => "<",
            CmpOp::Le => "<=",
            CmpOp::Gt => ">",
            CmpOp::Ge => ">=",
        };
        match (a, b) {
            (SqlExpr::Row(l), SqlExpr::Row(r)) => {
                if l.len() != r.len() {
                    return Err(Error::query_error(
                        QueryErrorKind::Syntax,
                        "unequal number of entries in row expressions",
                    ));
                }
                if l.is_empty() {
                    return Err(Error::Unsupported {
                        message: "cannot compare rows of zero length".into(),
                    });
                }
                let mut bl = self.bind_row_elements(l, params)?;
                let mut br = self.bind_row_elements(r, params)?;
                reject_row_srf(&bl)?;
                reject_row_srf(&br)?;
                let ordered = !matches!(op, CmpOp::Eq | CmpOp::Ne);
                for (li, ri) in bl.iter_mut().zip(&mut br) {
                    prepare_row_pair(li, ri, op_str, ordered, params, self.catalog)?;
                }
                if bl.len() == 1 {
                    let lhs = bl.pop().expect("len 1");
                    let rhs = br.pop().expect("len 1");
                    return Ok(TypedExpr::Cmp {
                        op,
                        lhs: Box::new(lhs),
                        rhs: Box::new(rhs),
                    });
                }
                match op {
                    CmpOp::Eq => {
                        let pairs = bl
                            .into_iter()
                            .zip(br)
                            .map(|(lhs, rhs)| TypedExpr::Cmp {
                                op: CmpOp::Eq,
                                lhs: Box::new(lhs),
                                rhs: Box::new(rhs),
                            })
                            .collect();
                        Ok(balanced_typed(pairs, TypedExpr::And))
                    }
                    CmpOp::Ne => {
                        let pairs = bl
                            .into_iter()
                            .zip(br)
                            .map(|(lhs, rhs)| TypedExpr::Cmp {
                                op: CmpOp::Ne,
                                lhs: Box::new(lhs),
                                rhs: Box::new(rhs),
                            })
                            .collect();
                        Ok(balanced_typed(pairs, TypedExpr::Or))
                    }
                    CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge => Ok(TypedExpr::RowCompare {
                        op,
                        lhs: bl,
                        rhs: br,
                    }),
                }
            }
            (SqlExpr::Row(elems), SqlExpr::Literal(Value::Null))
            | (SqlExpr::Literal(Value::Null), SqlExpr::Row(elems)) => {
                let bound = self.bind_row_elements(elems, params)?;
                reject_row_srf(&bound)?;
                if bound.is_empty() {
                    return Ok(TypedExpr::Literal(
                        Value::Null,
                        ExprType::Known(DataType::Bool),
                    ));
                }
                let guards: Vec<TypedExpr> = bound
                    .into_iter()
                    .map(|e| {
                        TypedExpr::Or(
                            Box::new(TypedExpr::IsNull(Box::new(e))),
                            Box::new(TypedExpr::Literal(
                                Value::Bool(true),
                                ExprType::Known(DataType::Bool),
                            )),
                        )
                    })
                    .collect();
                let all_true = balanced_typed(guards, TypedExpr::And);
                Ok(TypedExpr::And(
                    Box::new(all_true),
                    Box::new(TypedExpr::Literal(
                        Value::Null,
                        ExprType::Known(DataType::Bool),
                    )),
                ))
            }
            (SqlExpr::Row(_), SqlExpr::ScalarSubquery(_))
            | (SqlExpr::ScalarSubquery(_), SqlExpr::Row(_)) => Err(Error::Unsupported {
                message: "row comparison with scalar subquery is not supported".into(),
            }),
            (SqlExpr::Row(elems), other) => {
                let _ = self.bind_row_elements(elems, params)?;
                let bound_other = self.bind_expr_inner(other, params)?;
                Err(row_scalar_op_err(op_str, &bound_other, true))
            }
            (other, SqlExpr::Row(elems)) => {
                let bound_other = self.bind_expr_inner(other, params)?;
                let _ = self.bind_row_elements(elems, params)?;
                Err(row_scalar_op_err(op_str, &bound_other, false))
            }
            _ => unreachable!("bind_row_cmp requires at least one SqlExpr::Row operand"),
        }
    }

    #[inline(never)]
    pub(super) fn bind_row_is_null(
        &mut self,
        elems: &[SqlExpr],
        negated: bool,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        let bound = self.bind_row_elements(elems, params)?;
        if bound.is_empty() {
            // In PostgreSQL, `ROW() IS NULL` and `ROW() IS NOT NULL` are both vacuously TRUE.
            return Ok(TypedExpr::Literal(
                Value::Bool(true),
                ExprType::Known(DataType::Bool),
            ));
        }
        let tests: Vec<TypedExpr> = bound
            .into_iter()
            .map(|e| {
                let is_null = TypedExpr::IsNull(Box::new(e));
                if negated {
                    TypedExpr::Not(Box::new(is_null))
                } else {
                    is_null
                }
            })
            .collect();
        Ok(balanced_typed(tests, TypedExpr::And))
    }

    #[inline(never)]
    pub(super) fn bind_row_distinct_from(
        &mut self,
        a: &SqlExpr,
        b: &SqlExpr,
        negated: bool,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        let op_str = if negated {
            "IS NOT DISTINCT FROM"
        } else {
            "IS DISTINCT FROM"
        };
        match (a, b) {
            (SqlExpr::Row(l), SqlExpr::Row(r)) => {
                if l.len() != r.len() {
                    return Err(Error::query_error(
                        QueryErrorKind::Syntax,
                        "unequal number of entries in row expressions",
                    ));
                }
                if l.is_empty() {
                    // `ROW() IS DISTINCT FROM ROW()` is FALSE; `IS NOT DISTINCT FROM` is TRUE.
                    return Ok(TypedExpr::Literal(
                        Value::Bool(negated),
                        ExprType::Known(DataType::Bool),
                    ));
                }
                let mut bl = self.bind_row_elements(l, params)?;
                let mut br = self.bind_row_elements(r, params)?;
                for (li, ri) in bl.iter_mut().zip(&mut br) {
                    prepare_row_pair(li, ri, op_str, false, params, self.catalog)?;
                }
                let func_name = if negated {
                    "IS_NOT_DISTINCT_FROM"
                } else {
                    "IS_DISTINCT_FROM"
                };
                let pairs: Vec<TypedExpr> = bl
                    .into_iter()
                    .zip(br)
                    .map(|(li, ri)| TypedExpr::Func {
                        name: func_name.to_owned(),
                        args: vec![li, ri],
                        ty: ExprType::Known(DataType::Bool),
                    })
                    .collect();
                Ok(balanced_typed(
                    pairs,
                    if negated {
                        TypedExpr::And
                    } else {
                        TypedExpr::Or
                    },
                ))
            }
            (SqlExpr::Row(elems), SqlExpr::Literal(Value::Null))
            | (SqlExpr::Literal(Value::Null), SqlExpr::Row(elems)) => {
                let bound = self.bind_row_elements(elems, params)?;
                // A constructed `ROW(...)` record is itself non-null even when all fields are NULL,
                // so `ROW(...) IS DISTINCT FROM NULL` is always TRUE and `IS NOT DISTINCT FROM NULL`
                // is always FALSE, while evaluating every element left-to-right once so runtime
                // errors and volatile side effects match PostgreSQL.
                if bound.is_empty() {
                    return Ok(TypedExpr::Literal(
                        Value::Bool(!negated),
                        ExprType::Known(DataType::Bool),
                    ));
                }
                let guards: Vec<TypedExpr> = bound
                    .into_iter()
                    .map(|e| {
                        TypedExpr::Or(
                            Box::new(TypedExpr::IsNull(Box::new(e))),
                            Box::new(TypedExpr::Literal(
                                Value::Bool(true),
                                ExprType::Known(DataType::Bool),
                            )),
                        )
                    })
                    .collect();
                let all_true = balanced_typed(guards, TypedExpr::And);
                Ok(if negated {
                    TypedExpr::Not(Box::new(all_true))
                } else {
                    all_true
                })
            }
            (SqlExpr::Row(elems), other) => {
                let _ = self.bind_row_elements(elems, params)?;
                let bound_other = self.bind_expr_inner(other, params)?;
                Err(row_scalar_op_err(op_str, &bound_other, true))
            }
            (other, SqlExpr::Row(elems)) => {
                let bound_other = self.bind_expr_inner(other, params)?;
                let _ = self.bind_row_elements(elems, params)?;
                Err(row_scalar_op_err(op_str, &bound_other, false))
            }
            _ => unreachable!("bind_row_distinct_from requires at least one SqlExpr::Row operand"),
        }
    }

    #[inline(never)]
    pub(super) fn bind_row_in_list(
        &mut self,
        args: &[SqlExpr],
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        let Some((lhs_raw_expr, rhs_raw_list)) = args.split_first() else {
            return Err(invalid("empty IN list"));
        };
        let SqlExpr::Row(lhs_raw) = lhs_raw_expr else {
            let bound_lhs = self.bind_expr_inner(lhs_raw_expr, params)?;
            return Err(row_scalar_op_err("=", &bound_lhs, false));
        };
        let mut has_row_rhs = false;
        for item in rhs_raw_list {
            match item {
                SqlExpr::Row(rhs_raw) => {
                    has_row_rhs = true;
                    if rhs_raw.len() != lhs_raw.len() {
                        return Err(Error::query_error(
                            QueryErrorKind::Syntax,
                            "unequal number of entries in row expressions",
                        ));
                    }
                }
                SqlExpr::Literal(Value::Null) => {}
                other => {
                    let bound_other = self.bind_expr_inner(other, params)?;
                    return Err(row_scalar_op_err("=", &bound_other, true));
                }
            }
        }
        if lhs_raw.is_empty() {
            if has_row_rhs {
                return Err(Error::Unsupported {
                    message: "cannot compare rows of zero length".into(),
                });
            }
            return Ok(TypedExpr::Literal(
                Value::Null,
                ExprType::Known(DataType::Bool),
            ));
        }
        let mut bl = self.bind_row_elements(lhs_raw, params)?;
        reject_row_srf(&bl)?;
        let mut rows = Vec::with_capacity(rhs_raw_list.len());
        for item in rhs_raw_list {
            self.check_bind_budget()?;
            let mut br = match item {
                SqlExpr::Row(rhs_raw) => {
                    let bound = self.bind_row_elements(rhs_raw, params)?;
                    reject_row_srf(&bound)?;
                    bound
                }
                SqlExpr::Literal(Value::Null) => {
                    vec![TypedExpr::Literal(Value::Null, ExprType::Null); lhs_raw.len()]
                }
                _ => unreachable!("validated above"),
            };
            for (li, ri) in bl.iter_mut().zip(&mut br) {
                prepare_row_pair(li, ri, "=", false, params, self.catalog)?;
            }
            rows.push(br);
        }
        if rows.len() > 1 {
            for br in &mut rows {
                for (li, ri) in bl.iter_mut().zip(br.iter_mut()) {
                    prepare_row_pair(li, ri, "=", false, params, self.catalog)?;
                }
            }
        }
        Ok(TypedExpr::RowInList {
            lhs: bl,
            rows,
            negated: false,
        })
    }

    #[inline(never)]
    pub(super) fn bind_row_between(
        &mut self,
        args: &[SqlExpr],
        symmetric: bool,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        let [subj, low, high] = args else {
            return Err(invalid("BETWEEN requires 3 arguments"));
        };
        let ge = self.bind_row_cmp(CmpOp::Ge, subj, low, params)?;
        let le = self.bind_row_cmp(CmpOp::Le, subj, high, params)?;
        let fwd = TypedExpr::And(Box::new(ge), Box::new(le));
        if !symmetric {
            return Ok(fwd);
        }
        self.check_bind_budget()?;
        let rge = self.bind_row_cmp(CmpOp::Ge, subj, high, params)?;
        let rle = self.bind_row_cmp(CmpOp::Le, subj, low, params)?;
        let rev = TypedExpr::And(Box::new(rge), Box::new(rle));
        Ok(TypedExpr::Or(Box::new(fwd), Box::new(rev)))
    }

    #[inline(never)]
    pub(super) fn bind_in_subquery_expr(
        &mut self,
        expr: &SqlExpr,
        subquery: &SelectStmt,
        negated: bool,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        if let SqlExpr::Row(elems) = expr {
            return self.bind_row_in_subquery(elems, subquery, negated, params);
        }
        let mut lhs = self.bind_expr_inner(expr, params)?;
        let mut bound_sub = Box::new(self.bind_select(subquery, params)?);
        if bound_sub.output_schema.len() != 1 {
            return Err(invalid(format!(
                "subquery must return only one column (returned {})",
                bound_sub.output_schema.len()
            )));
        }
        self.bind_in_subquery_col(&mut lhs, &mut bound_sub, 0, params)?;
        Ok(TypedExpr::InSubquery {
            expr: Box::new(lhs),
            subquery: bound_sub,
            negated,
        })
    }

    fn bind_row_in_subquery(
        &mut self,
        elems: &[SqlExpr],
        subquery: &SelectStmt,
        negated: bool,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        let mut lhs = self.bind_row_elements(elems, params)?;
        reject_row_srf(&lhs)?;
        let mut bound_sub = Box::new(self.bind_select(subquery, params)?);
        let sub_cols = bound_sub.output_schema.len();
        if lhs.len() < sub_cols {
            return Err(Error::query_error(
                QueryErrorKind::Syntax,
                "subquery has too many columns",
            ));
        }
        if lhs.len() > sub_cols {
            return Err(Error::query_error(
                QueryErrorKind::Syntax,
                "subquery has too few columns",
            ));
        }
        if lhs.is_empty() {
            return Err(Error::Unsupported {
                message: "cannot compare rows of zero length".into(),
            });
        }
        for (col_idx, l) in lhs.iter_mut().enumerate() {
            self.bind_in_subquery_col(l, &mut bound_sub, col_idx, params)?;
        }
        if lhs.len() == 1 {
            let single = lhs.pop().expect("len 1");
            return Ok(TypedExpr::InSubquery {
                expr: Box::new(single),
                subquery: bound_sub,
                negated,
            });
        }
        Ok(TypedExpr::RowInSubquery {
            exprs: lhs,
            subquery: bound_sub,
            negated,
        })
    }

    fn bind_in_subquery_col(
        &mut self,
        lhs: &mut TypedExpr,
        bound_sub: &mut BoundSelect,
        col_idx: usize,
        params: &mut [Option<DataType>],
    ) -> Result<()> {
        if bound_select_col_type(bound_sub, col_idx).is_none()
            && let Some(ldt) = lhs.data_type()
        {
            propagate_union_col_type(bound_sub, col_idx, ldt, params, self.catalog)?;
            if let Some((_, dt)) = bound_sub.output_schema.get_mut(col_idx) {
                *dt = ldt;
            }
        }
        if let Some(sub_dt) = bound_sub.output_schema.get(col_idx).map(|(_, dt)| *dt) {
            if let TypedExpr::Param { index, ty } = lhs {
                set_param(params, *index, sub_dt);
                if *ty == ExprType::Unknown {
                    *ty = ExprType::Known(sub_dt);
                }
            } else {
                coerce_untyped_literal_to(lhs, sub_dt, self.catalog)?;
            }
            if !matches!(lhs, TypedExpr::Literal(Value::Null, _))
                && let (Some(ldt), Some(rdt)) =
                    (lhs.data_type(), bound_select_col_type(bound_sub, col_idx))
                && BinaryTypeCoercer::comparison_type(ldt, rdt).is_none()
            {
                return Err(Error::query_error(
                    QueryErrorKind::UndefinedFunction,
                    format!(
                        "operator does not exist: {} IN {}",
                        ldt.pg_type_name(),
                        rdt.pg_type_name()
                    ),
                ));
            }
        }
        Ok(())
    }
}
