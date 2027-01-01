//! Binary WAL and checkpoint codec for [`IndexExpr`], [`IndexKey`], and [`CastTarget`]
//! (`docs/internals/indexes-and-segments.md`, `CATALOG_KIND_VERSION_14`).

use rizzdb_core::ast::CmpOp;
use rizzdb_core::{
    CastTarget, CatalogExpr, ColumnId, ColumnTypeBound, IndexArithOp, IndexExpr, IndexKey,
    MAX_CATALOG_EXPR_DEPTH, MAX_CATALOG_EXPR_NODES, SequenceId,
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

/// Encodes a [`CatalogExpr`] node recursively (tags `0..=16`).
pub(super) fn put_catalog_expr(w: &mut Writer, expr: &CatalogExpr) {
    put_index_expr(w, expr);
}

/// Encodes an [`IndexExpr`] / [`CatalogExpr`] node recursively.
pub(super) fn put_index_expr(w: &mut Writer, expr: &CatalogExpr) {
    match expr {
        CatalogExpr::Column(c) => {
            w.u8(0);
            w.u16(c.get());
        }
        CatalogExpr::Literal(v) => {
            w.u8(1);
            put_value(w, v);
        }
        CatalogExpr::Cast { expr, target } => {
            w.u8(2);
            put_index_expr(w, expr);
            put_cast_target(w, target);
        }
        CatalogExpr::Neg(e) => {
            w.u8(3);
            put_index_expr(w, e);
        }
        CatalogExpr::And(a, b) => {
            w.u8(6);
            put_index_expr(w, a);
            put_index_expr(w, b);
        }
        CatalogExpr::Or(a, b) => {
            w.u8(7);
            put_index_expr(w, a);
            put_index_expr(w, b);
        }
        CatalogExpr::Not(a) => {
            w.u8(8);
            put_index_expr(w, a);
        }
        CatalogExpr::IsNull(a) => {
            w.u8(9);
            put_index_expr(w, a);
        }
        CatalogExpr::SequenceRef(id) => {
            w.u8(16);
            w.u32(id.get());
        }
        other => put_compound_index_expr(w, other),
    }
}

fn put_compound_index_expr(w: &mut Writer, expr: &CatalogExpr) {
    match expr {
        CatalogExpr::BinOp {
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
        CatalogExpr::Cmp { op, lhs, rhs } => {
            w.u8(5);
            w.u8(cmp_op_tag(*op));
            put_index_expr(w, lhs);
            put_index_expr(w, rhs);
        }
        CatalogExpr::Like {
            expr,
            pattern,
            negated,
        } => {
            w.u8(10);
            w.u8(u8::from(*negated));
            put_index_expr(w, expr);
            put_index_expr(w, pattern);
        }
        CatalogExpr::InList {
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
        CatalogExpr::Case {
            operand,
            branches,
            else_expr,
        } => put_case_expr(w, operand.as_deref(), branches, else_expr.as_deref()),
        CatalogExpr::Func {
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
        CatalogExpr::RowCompare { op, lhs, rhs } => {
            w.u8(14);
            w.u8(cmp_op_tag(*op));
            w.len(lhs.len());
            for e in lhs {
                put_index_expr(w, e);
            }
            w.len(rhs.len());
            for e in rhs {
                put_index_expr(w, e);
            }
        }
        CatalogExpr::RowInList { lhs, rows, negated } => {
            w.u8(15);
            w.u8(u8::from(*negated));
            w.len(lhs.len());
            for e in lhs {
                put_index_expr(w, e);
            }
            w.len(rows.len());
            for row in rows {
                w.len(row.len());
                for e in row {
                    put_index_expr(w, e);
                }
            }
        }
        _ => unreachable!("handled in put_index_expr"),
    }
}

fn put_case_expr(
    w: &mut Writer,
    operand: Option<&CatalogExpr>,
    branches: &[(CatalogExpr, CatalogExpr)],
    else_expr: Option<&CatalogExpr>,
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

/// Decodes an [`IndexExpr`] (index-only mode: rejects volatile/catalog funcs and tags `14..=16`),
/// enforcing [`MAX_CATALOG_EXPR_DEPTH`] and [`MAX_CATALOG_EXPR_NODES`].
pub(super) fn get_index_expr(r: &mut Reader<'_>) -> DecodeResult<IndexExpr> {
    let mut nodes = 0usize;
    get_expr_inner(r, 1, &mut nodes, false)
}

/// Decodes a general [`CatalogExpr`] (`CHECK` / `DEFAULT` mode: permits tags `0..=16` and
/// volatile/catalog functions), enforcing [`MAX_CATALOG_EXPR_DEPTH`] and [`MAX_CATALOG_EXPR_NODES`].
pub(super) fn get_catalog_expr(r: &mut Reader<'_>) -> DecodeResult<CatalogExpr> {
    let mut nodes = 0usize;
    get_expr_inner(r, 1, &mut nodes, true)
}

fn get_expr_inner(
    r: &mut Reader<'_>,
    depth: usize,
    nodes: &mut usize,
    allow_non_index: bool,
) -> DecodeResult<CatalogExpr> {
    if depth > MAX_CATALOG_EXPR_DEPTH {
        return Err(CodecError::Corrupt("index expression exceeds max depth"));
    }
    *nodes += 1;
    if *nodes > MAX_CATALOG_EXPR_NODES {
        return Err(CodecError::Corrupt(
            "index expression exceeds max node count",
        ));
    }
    let next = depth + 1;
    match r.u8()? {
        0 => Ok(CatalogExpr::Column(ColumnId::new(r.u16()?))),
        1 => Ok(CatalogExpr::Literal(get_value(r)?)),
        2 => Ok(CatalogExpr::Cast {
            expr: Box::new(get_expr_inner(r, next, nodes, allow_non_index)?),
            target: get_cast_target(r, 0)?,
        }),
        3 => Ok(CatalogExpr::Neg(Box::new(get_expr_inner(
            r,
            next,
            nodes,
            allow_non_index,
        )?))),
        4 => get_binop_expr(r, next, nodes, allow_non_index),
        5 => Ok(CatalogExpr::Cmp {
            op: decode_cmp_op(r.u8()?)?,
            lhs: Box::new(get_expr_inner(r, next, nodes, allow_non_index)?),
            rhs: Box::new(get_expr_inner(r, next, nodes, allow_non_index)?),
        }),
        6 => Ok(CatalogExpr::And(
            Box::new(get_expr_inner(r, next, nodes, allow_non_index)?),
            Box::new(get_expr_inner(r, next, nodes, allow_non_index)?),
        )),
        7 => Ok(CatalogExpr::Or(
            Box::new(get_expr_inner(r, next, nodes, allow_non_index)?),
            Box::new(get_expr_inner(r, next, nodes, allow_non_index)?),
        )),
        8 => Ok(CatalogExpr::Not(Box::new(get_expr_inner(
            r,
            next,
            nodes,
            allow_non_index,
        )?))),
        9 => Ok(CatalogExpr::IsNull(Box::new(get_expr_inner(
            r,
            next,
            nodes,
            allow_non_index,
        )?))),
        10 => Ok(CatalogExpr::Like {
            negated: r.bool()?,
            expr: Box::new(get_expr_inner(r, next, nodes, allow_non_index)?),
            pattern: Box::new(get_expr_inner(r, next, nodes, allow_non_index)?),
        }),
        11 => get_in_list_expr(r, next, nodes, allow_non_index),
        12 => get_case_expr(r, next, nodes, allow_non_index),
        13 => get_func_expr(r, next, nodes, allow_non_index),
        14 if allow_non_index => get_row_compare_expr(r, next, nodes),
        15 if allow_non_index => get_row_in_list_expr(r, next, nodes),
        16 if allow_non_index => Ok(CatalogExpr::SequenceRef(SequenceId::new(r.u32()?))),
        t => Err(CodecError::InvalidTag {
            what: "index expr kind",
            tag: t,
        }),
    }
}

fn get_binop_expr(
    r: &mut Reader<'_>,
    depth: usize,
    nodes: &mut usize,
    allow_non_index: bool,
) -> DecodeResult<CatalogExpr> {
    let op_tag = r.u8()?;
    let op = IndexArithOp::from_u8(op_tag).ok_or(CodecError::InvalidTag {
        what: "index expr arith op",
        tag: op_tag,
    })?;
    let lhs = Box::new(get_expr_inner(r, depth, nodes, allow_non_index)?);
    let rhs = Box::new(get_expr_inner(r, depth, nodes, allow_non_index)?);
    let result_type = get_opt_data_type(r)?;
    Ok(CatalogExpr::BinOp {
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
    allow_non_index: bool,
) -> DecodeResult<CatalogExpr> {
    let negated = r.bool()?;
    let expr = Box::new(get_expr_inner(r, depth, nodes, allow_non_index)?);
    let n = r.count(1)?;
    let mut values = Vec::with_capacity(n);
    for _ in 0..n {
        values.push(get_value(r)?);
    }
    Ok(CatalogExpr::InList {
        expr,
        values,
        negated,
    })
}

fn get_case_expr(
    r: &mut Reader<'_>,
    depth: usize,
    nodes: &mut usize,
    allow_non_index: bool,
) -> DecodeResult<CatalogExpr> {
    let operand = if r.bool()? {
        Some(Box::new(get_expr_inner(r, depth, nodes, allow_non_index)?))
    } else {
        None
    };
    let n = r.count(2)?;
    let mut branches = Vec::with_capacity(n);
    for _ in 0..n {
        let w = get_expr_inner(r, depth, nodes, allow_non_index)?;
        let t = get_expr_inner(r, depth, nodes, allow_non_index)?;
        branches.push((w, t));
    }
    let else_expr = if r.bool()? {
        Some(Box::new(get_expr_inner(r, depth, nodes, allow_non_index)?))
    } else {
        None
    };
    Ok(CatalogExpr::Case {
        operand,
        branches,
        else_expr,
    })
}

fn get_func_expr(
    r: &mut Reader<'_>,
    depth: usize,
    nodes: &mut usize,
    allow_non_index: bool,
) -> DecodeResult<CatalogExpr> {
    let name = r.str()?;
    let op = rizzdb_core::BuiltinScalarOp::from_name(&name).ok_or(CodecError::Corrupt(
        "unknown scalar function in index expression",
    ))?;
    if !allow_non_index && (op.is_volatile() || op.is_catalog_func()) {
        return Err(CodecError::Corrupt(
            "volatile scalar function in index expression",
        ));
    }
    let n = r.count(1)?;
    let mut args = Vec::with_capacity(n);
    for _ in 0..n {
        args.push(get_expr_inner(r, depth, nodes, allow_non_index)?);
    }
    let result_type = get_opt_data_type(r)?;
    Ok(CatalogExpr::Func {
        op,
        args,
        result_type,
    })
}

fn get_row_compare_expr(
    r: &mut Reader<'_>,
    depth: usize,
    nodes: &mut usize,
) -> DecodeResult<CatalogExpr> {
    let op = decode_cmp_op(r.u8()?)?;
    let n_lhs = r.count(1)?;
    if n_lhs == 0 {
        return Err(CodecError::Corrupt("empty row compare lhs"));
    }
    let mut lhs = Vec::with_capacity(n_lhs);
    for _ in 0..n_lhs {
        lhs.push(get_expr_inner(r, depth, nodes, true)?);
    }
    let n_rhs = r.count(1)?;
    if n_rhs != n_lhs {
        return Err(CodecError::Corrupt("row compare arity mismatch"));
    }
    let mut rhs = Vec::with_capacity(n_rhs);
    for _ in 0..n_rhs {
        rhs.push(get_expr_inner(r, depth, nodes, true)?);
    }
    Ok(CatalogExpr::RowCompare { op, lhs, rhs })
}

fn get_row_in_list_expr(
    r: &mut Reader<'_>,
    depth: usize,
    nodes: &mut usize,
) -> DecodeResult<CatalogExpr> {
    let negated = r.bool()?;
    let n_lhs = r.count(1)?;
    if n_lhs == 0 {
        return Err(CodecError::Corrupt("empty row IN lhs"));
    }
    let mut lhs = Vec::with_capacity(n_lhs);
    for _ in 0..n_lhs {
        lhs.push(get_expr_inner(r, depth, nodes, true)?);
    }
    let n_rows = r.count(4)?;
    let mut rows = Vec::with_capacity(n_rows);
    for _ in 0..n_rows {
        let n_cols = r.count(1)?;
        if n_cols != n_lhs {
            return Err(CodecError::Corrupt("row IN item arity mismatch"));
        }
        let mut row = Vec::with_capacity(n_cols);
        for _ in 0..n_cols {
            row.push(get_expr_inner(r, depth, nodes, true)?);
        }
        rows.push(row);
    }
    Ok(CatalogExpr::RowInList { lhs, rows, negated })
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
