//! Binary WAL and checkpoint codec for [`IndexExpr`], [`IndexKey`], and [`CastTarget`]
//! (`docs/internals/indexes-and-segments.md`, `CATALOG_KIND_VERSION_14`).

use rizzdb_core::ast::CmpOp;
use rizzdb_core::{
    CastTarget, ColumnId, ColumnTypeBound, IndexArithOp, IndexExpr, IndexKey, MAX_INDEX_EXPR_DEPTH,
    MAX_INDEX_EXPR_NODES,
};

use super::CodecError;
use super::DecodeResult;
use super::primitives::{Reader, Writer, get_value, put_value};
use super::records::{get_data_type, put_data_type};

const MAX_CAST_ARRAY_DEPTH: usize = 16;

fn cmp_op_tag(op: CmpOp) -> u8 {
    match op {
        CmpOp::Eq => 0,
        CmpOp::Ne => 1,
        CmpOp::Lt => 2,
        CmpOp::Le => 3,
        CmpOp::Gt => 4,
        CmpOp::Ge => 5,
    }
}

fn decode_cmp_op(tag: u8) -> DecodeResult<CmpOp> {
    match tag {
        0 => Ok(CmpOp::Eq),
        1 => Ok(CmpOp::Ne),
        2 => Ok(CmpOp::Lt),
        3 => Ok(CmpOp::Le),
        4 => Ok(CmpOp::Gt),
        5 => Ok(CmpOp::Ge),
        t => Err(CodecError::InvalidTag {
            what: "index expr cmp op",
            tag: t,
        }),
    }
}

fn put_opt_data_type(w: &mut Writer, dt: Option<rizzdb_core::DataType>) {
    match dt {
        None => w.u8(0),
        Some(dt) => {
            w.u8(1);
            put_data_type(w, dt);
        }
    }
}

fn get_opt_data_type(r: &mut Reader<'_>) -> DecodeResult<Option<rizzdb_core::DataType>> {
    match r.u8()? {
        0 => Ok(None),
        1 => Ok(Some(get_data_type(r)?)),
        t => Err(CodecError::InvalidTag {
            what: "optional data type",
            tag: t,
        }),
    }
}

fn put_cast_target(w: &mut Writer, target: &CastTarget) {
    match target {
        CastTarget::Scalar { data_type, bound } => {
            w.u8(0);
            put_data_type(w, *data_type);
            match bound {
                None => w.u8(0),
                Some(ColumnTypeBound::Varchar(n)) => {
                    w.u8(1);
                    w.u32(*n);
                }
                Some(ColumnTypeBound::Char(n)) => {
                    w.u8(2);
                    w.u32(*n);
                }
            }
        }
        CastTarget::UnboundedNumeric => w.u8(1),
        CastTarget::Array(elem) => {
            w.u8(2);
            put_cast_target(w, elem);
        }
    }
}

fn get_cast_target(r: &mut Reader<'_>, depth: usize) -> DecodeResult<CastTarget> {
    if depth > MAX_CAST_ARRAY_DEPTH {
        return Err(CodecError::Corrupt("cast target array nesting too deep"));
    }
    match r.u8()? {
        0 => {
            let data_type = get_data_type(r)?;
            let bound = match r.u8()? {
                0 => None,
                1 => {
                    let n = r.u32()?;
                    if n == 0 {
                        return Err(CodecError::Corrupt("varchar cast bound must be >= 1"));
                    }
                    Some(ColumnTypeBound::Varchar(n))
                }
                2 => {
                    let n = r.u32()?;
                    if n == 0 {
                        return Err(CodecError::Corrupt("char cast bound must be >= 1"));
                    }
                    Some(ColumnTypeBound::Char(n))
                }
                t => {
                    return Err(CodecError::InvalidTag {
                        what: "cast target bound",
                        tag: t,
                    });
                }
            };
            Ok(CastTarget::Scalar { data_type, bound })
        }
        1 => Ok(CastTarget::UnboundedNumeric),
        2 => Ok(CastTarget::Array(Box::new(get_cast_target(r, depth + 1)?))),
        t => Err(CodecError::InvalidTag {
            what: "cast target kind",
            tag: t,
        }),
    }
}

/// Encodes an [`IndexExpr`] node recursively.
pub(super) fn put_index_expr(w: &mut Writer, expr: &IndexExpr) {
    match expr {
        IndexExpr::Column(c) => {
            w.u8(0);
            w.u16(c.get());
        }
        IndexExpr::Literal(v) => {
            w.u8(1);
            put_value(w, v);
        }
        IndexExpr::Cast { expr, target } => {
            w.u8(2);
            put_index_expr(w, expr);
            put_cast_target(w, target);
        }
        IndexExpr::Neg(e) => {
            w.u8(3);
            put_index_expr(w, e);
        }
        IndexExpr::And(a, b) => {
            w.u8(6);
            put_index_expr(w, a);
            put_index_expr(w, b);
        }
        IndexExpr::Or(a, b) => {
            w.u8(7);
            put_index_expr(w, a);
            put_index_expr(w, b);
        }
        IndexExpr::Not(a) => {
            w.u8(8);
            put_index_expr(w, a);
        }
        IndexExpr::IsNull(a) => {
            w.u8(9);
            put_index_expr(w, a);
        }
        other => put_compound_index_expr(w, other),
    }
}

fn put_compound_index_expr(w: &mut Writer, expr: &IndexExpr) {
    match expr {
        IndexExpr::BinOp {
            op,
            lhs,
            rhs,
            result_type,
        } => {
            w.u8(4);
            w.u8(op.to_u8());
            put_index_expr(w, lhs);
            put_index_expr(w, rhs);
            put_opt_data_type(w, *result_type);
        }
        IndexExpr::Cmp { op, lhs, rhs } => {
            w.u8(5);
            w.u8(cmp_op_tag(*op));
            put_index_expr(w, lhs);
            put_index_expr(w, rhs);
        }
        IndexExpr::Like {
            expr,
            pattern,
            negated,
        } => {
            w.u8(10);
            w.u8(u8::from(*negated));
            put_index_expr(w, expr);
            put_index_expr(w, pattern);
        }
        IndexExpr::InList {
            expr,
            values,
            negated,
        } => {
            w.u8(11);
            w.u8(u8::from(*negated));
            put_index_expr(w, expr);
            w.len(values.len());
            for v in values {
                put_value(w, v);
            }
        }
        IndexExpr::Case {
            operand,
            branches,
            else_expr,
        } => put_case_expr(w, operand.as_deref(), branches, else_expr.as_deref()),
        IndexExpr::Func {
            op,
            args,
            result_type,
        } => {
            w.u8(13);
            w.str(op.as_str());
            w.len(args.len());
            for a in args {
                put_index_expr(w, a);
            }
            put_opt_data_type(w, *result_type);
        }
        _ => unreachable!("handled in put_index_expr"),
    }
}

fn put_case_expr(
    w: &mut Writer,
    operand: Option<&IndexExpr>,
    branches: &[(IndexExpr, IndexExpr)],
    else_expr: Option<&IndexExpr>,
) {
    w.u8(12);
    w.u8(u8::from(operand.is_some()));
    if let Some(op) = operand {
        put_index_expr(w, op);
    }
    w.len(branches.len());
    for (when_e, then_e) in branches {
        put_index_expr(w, when_e);
        put_index_expr(w, then_e);
    }
    w.u8(u8::from(else_expr.is_some()));
    if let Some(el) = else_expr {
        put_index_expr(w, el);
    }
}

/// Decodes an [`IndexExpr`], enforcing [`MAX_INDEX_EXPR_DEPTH`] and [`MAX_INDEX_EXPR_NODES`].
pub(super) fn get_index_expr(r: &mut Reader<'_>) -> DecodeResult<IndexExpr> {
    let mut nodes = 0usize;
    get_index_expr_inner(r, 1, &mut nodes)
}

fn get_index_expr_inner(
    r: &mut Reader<'_>,
    depth: usize,
    nodes: &mut usize,
) -> DecodeResult<IndexExpr> {
    if depth > MAX_INDEX_EXPR_DEPTH {
        return Err(CodecError::Corrupt("index expression exceeds max depth"));
    }
    *nodes += 1;
    if *nodes > MAX_INDEX_EXPR_NODES {
        return Err(CodecError::Corrupt(
            "index expression exceeds max node count",
        ));
    }
    let next = depth + 1;
    match r.u8()? {
        0 => Ok(IndexExpr::Column(ColumnId::new(r.u16()?))),
        1 => Ok(IndexExpr::Literal(get_value(r)?)),
        2 => Ok(IndexExpr::Cast {
            expr: Box::new(get_index_expr_inner(r, next, nodes)?),
            target: get_cast_target(r, 0)?,
        }),
        3 => Ok(IndexExpr::Neg(Box::new(get_index_expr_inner(
            r, next, nodes,
        )?))),
        4 => get_binop_expr(r, next, nodes),
        5 => Ok(IndexExpr::Cmp {
            op: decode_cmp_op(r.u8()?)?,
            lhs: Box::new(get_index_expr_inner(r, next, nodes)?),
            rhs: Box::new(get_index_expr_inner(r, next, nodes)?),
        }),
        6 => Ok(IndexExpr::And(
            Box::new(get_index_expr_inner(r, next, nodes)?),
            Box::new(get_index_expr_inner(r, next, nodes)?),
        )),
        7 => Ok(IndexExpr::Or(
            Box::new(get_index_expr_inner(r, next, nodes)?),
            Box::new(get_index_expr_inner(r, next, nodes)?),
        )),
        8 => Ok(IndexExpr::Not(Box::new(get_index_expr_inner(
            r, next, nodes,
        )?))),
        9 => Ok(IndexExpr::IsNull(Box::new(get_index_expr_inner(
            r, next, nodes,
        )?))),
        10 => Ok(IndexExpr::Like {
            negated: r.bool()?,
            expr: Box::new(get_index_expr_inner(r, next, nodes)?),
            pattern: Box::new(get_index_expr_inner(r, next, nodes)?),
        }),
        11 => get_in_list_expr(r, next, nodes),
        12 => get_case_expr(r, next, nodes),
        13 => get_func_expr(r, next, nodes),
        t => Err(CodecError::InvalidTag {
            what: "index expr kind",
            tag: t,
        }),
    }
}

fn get_binop_expr(r: &mut Reader<'_>, depth: usize, nodes: &mut usize) -> DecodeResult<IndexExpr> {
    let op_tag = r.u8()?;
    let op = IndexArithOp::from_u8(op_tag).ok_or(CodecError::InvalidTag {
        what: "index expr arith op",
        tag: op_tag,
    })?;
    let lhs = Box::new(get_index_expr_inner(r, depth, nodes)?);
    let rhs = Box::new(get_index_expr_inner(r, depth, nodes)?);
    let result_type = get_opt_data_type(r)?;
    Ok(IndexExpr::BinOp {
        op,
        lhs,
        rhs,
        result_type,
    })
}

fn get_in_list_expr(
    r: &mut Reader<'_>,
    depth: usize,
    nodes: &mut usize,
) -> DecodeResult<IndexExpr> {
    let negated = r.bool()?;
    let expr = Box::new(get_index_expr_inner(r, depth, nodes)?);
    let n = r.count(1)?;
    let mut values = Vec::with_capacity(n);
    for _ in 0..n {
        values.push(get_value(r)?);
    }
    Ok(IndexExpr::InList {
        expr,
        values,
        negated,
    })
}

fn get_case_expr(r: &mut Reader<'_>, depth: usize, nodes: &mut usize) -> DecodeResult<IndexExpr> {
    let operand = if r.bool()? {
        Some(Box::new(get_index_expr_inner(r, depth, nodes)?))
    } else {
        None
    };
    let n = r.count(2)?;
    let mut branches = Vec::with_capacity(n);
    for _ in 0..n {
        let w = get_index_expr_inner(r, depth, nodes)?;
        let t = get_index_expr_inner(r, depth, nodes)?;
        branches.push((w, t));
    }
    let else_expr = if r.bool()? {
        Some(Box::new(get_index_expr_inner(r, depth, nodes)?))
    } else {
        None
    };
    Ok(IndexExpr::Case {
        operand,
        branches,
        else_expr,
    })
}

fn get_func_expr(r: &mut Reader<'_>, depth: usize, nodes: &mut usize) -> DecodeResult<IndexExpr> {
    let name = r.str()?;
    let op = rizzdb_core::BuiltinScalarOp::from_name(&name).ok_or(CodecError::Corrupt(
        "unknown scalar function in index expression",
    ))?;
    if op.is_volatile() {
        return Err(CodecError::Corrupt(
            "volatile scalar function in index expression",
        ));
    }
    let n = r.count(1)?;
    let mut args = Vec::with_capacity(n);
    for _ in 0..n {
        args.push(get_index_expr_inner(r, depth, nodes)?);
    }
    let result_type = get_opt_data_type(r)?;
    Ok(IndexExpr::Func {
        op,
        args,
        result_type,
    })
}

/// Encodes one [`IndexKey`] element (tag `0` = plain column, tag `1` = expression).
pub(super) fn put_index_key(w: &mut Writer, key: &IndexKey) {
    match key {
        IndexKey::Column(c) => {
            w.u8(0);
            w.u16(c.get());
        }
        IndexKey::Expr { expr, data_type } => {
            w.u8(1);
            put_data_type(w, *data_type);
            put_index_expr(w, expr);
        }
    }
}

/// Decodes one [`IndexKey`] element.
pub(super) fn get_index_key(r: &mut Reader<'_>) -> DecodeResult<IndexKey> {
    match r.u8()? {
        0 => Ok(IndexKey::Column(ColumnId::new(r.u16()?))),
        1 => {
            let data_type = get_data_type(r)?;
            let expr = get_index_expr(r)?;
            Ok(IndexKey::Expr { expr, data_type })
        }
        t => Err(CodecError::InvalidTag {
            what: "index key kind",
            tag: t,
        }),
    }
}
