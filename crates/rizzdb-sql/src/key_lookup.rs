//! Statements a primary-key read answers directly (ADR-0062): a point lookup, an `IN` list of
//! keys, or a key range. The shape is found once from the parsed statement; its column
//! references are resolved against the table definition at execution by the binder's own
//! scope rule ([`crate::resolve_named`], ADR-0068) and `ORDER BY` name rule, so the shortcut
//! never names a column differently from the binder.

use rizzdb_core::ast::CmpOp;
use rizzdb_core::{ColumnId, DataType, Result, TableDef};

use crate::ir::{order_output_hits, resolve_named};
use crate::parser::{ColRef, OrderTarget, SelectItem, SelectStmt, SqlArg, SqlExpr};

/// One end of a key range.
#[derive(Clone, Debug)]
pub enum ArgBound {
    /// No bound on this side.
    Unbounded,
    /// Keys equal to the argument are in the range.
    Included(SqlArg),
    /// Keys equal to the argument are not.
    Excluded(SqlArg),
}

/// The keys a [`KeyLookup`] reads.
#[derive(Clone, Debug)]
pub enum KeyArgs {
    /// `key = arg`.
    Point(SqlArg),
    /// `key = a OR key = b OR ...` (at least two arguments).
    InList(Vec<SqlArg>),
    /// `key >(=) lower AND key <(=) upper`, either end optional.
    Range {
        /// Lower end.
        lower: ArgBound,
        /// Upper end.
        upper: ArgBound,
    },
}

/// A single-table `SELECT` of plain columns whose filter names only its key column (see
/// [`KeyLookup::analyze`]).
#[derive(Clone, Debug)]
pub struct KeyLookup {
    table: String,
    qualifier: String,
    keys: Vec<ColRef>,
    args: KeyArgs,
    /// `None` for `*`; else each item's column and alias.
    items: Option<Vec<(ColRef, Option<String>)>>,
    order_key: Option<ColRef>,
    limit: Option<usize>,
    offset: usize,
}

/// A [`KeyLookup`] resolved against its table: the key column and the output columns (column,
/// output name, type), in output order.
#[derive(Clone, Debug)]
pub struct ResolvedLookup {
    /// The table's one primary-key column.
    pub key: ColumnId,
    /// Output columns.
    pub projection: Vec<(ColumnId, String, DataType)>,
}

impl KeyLookup {
    /// The shape of `select` when it reads one table (no derived table, table function, join,
    /// grouping, `DISTINCT`, `WITH` item, `UNION` or subquery), outputs `*` or plain columns,
    /// and filters by `col = arg`, an `OR` of such equalities on one column, or one or two range
    /// comparisons of one column against arguments (a range may be ordered by that column,
    /// ascending, and limited). Whether the column is the key is decided by [`Self::resolve`].
    #[must_use]
    pub fn analyze(select: &SelectStmt) -> Option<Self> {
        let from = select.from.as_ref()?;
        if select.distinct
            || select.having.is_some()
            || !select.joins.is_empty()
            || !select.group_by.is_empty()
            || !select.ctes.is_empty()
            || !select.unions.is_empty()
            || select.limit_expr.is_some()
            || select.offset_expr.is_some()
            || from.subquery.is_some()
            || from.table_func.is_some()
            || from.with_ordinality
            || !from.column_aliases.is_empty()
        {
            return None;
        }
        let items = match select.items.as_slice() {
            [SelectItem::Wildcard] => None,
            items => Some(
                items
                    .iter()
                    .map(|item| match item {
                        SelectItem::Column { col, alias } => Some((col.clone(), alias.clone())),
                        _ => None,
                    })
                    .collect::<Option<Vec<_>>>()?,
            ),
        };
        let filter = select.filter.as_ref()?;
        let unordered_once = select.order_by.is_empty() && select.offset.is_none();
        let (keys, args) = if let Some((key, arg)) = equality(filter).filter(|_| unordered_once) {
            (vec![key.clone()], KeyArgs::Point(arg))
        } else if matches!(filter, SqlExpr::Or(..))
            && unordered_once
            && select.limit.is_none_or(|n| n == 0)
        {
            let mut keys = Vec::new();
            let mut args = Vec::new();
            equalities(filter, &mut keys, &mut args)?;
            (args.len() >= 2).then_some(())?;
            (keys, KeyArgs::InList(args))
        } else {
            range(filter)?
        };
        let order_key = match select.order_by.as_slice() {
            [] => None,
            [o] if !o.order.is_desc() && matches!(args, KeyArgs::Range { .. }) => {
                let OrderTarget::Col(col) = &o.target else {
                    return None;
                };
                Some(col.clone())
            }
            _ => return None,
        };
        Some(Self {
            table: from.name.clone(),
            qualifier: from.qualifier(),
            keys,
            args,
            items,
            order_key,
            limit: select.limit,
            offset: select.offset.unwrap_or(0),
        })
    }

    /// The table read.
    #[must_use]
    pub fn table(&self) -> &str {
        &self.table
    }

    /// The keys read.
    #[must_use]
    pub fn args(&self) -> &KeyArgs {
        &self.args
    }

    /// The statement's `LIMIT`.
    #[must_use]
    pub fn limit(&self) -> Option<usize> {
        self.limit
    }

    /// The statement's `OFFSET` (`0` when absent).
    #[must_use]
    pub fn offset(&self) -> usize {
        self.offset
    }

    /// Resolves the shape against `def`: `None` when the filtered column is not `def`'s one
    /// primary-key column, a column does not resolve, or the order is not by the key; the full
    /// path then runs the statement (and reports any error).
    ///
    /// # Errors
    ///
    /// `InvalidQuery` when a reference is ambiguous.
    pub fn resolve(&self, def: &TableDef) -> Result<Option<ResolvedLookup>> {
        let [pk] = def.primary_key.as_slice() else {
            return Ok(None);
        };
        let live: Vec<(ColumnId, &str, DataType)> = def
            .live_columns()
            .map(|(id, c)| (id, c.name.as_str(), c.data_type))
            .collect();
        let resolve = |r: &ColRef| -> Result<Option<usize>> {
            resolve_named(
                r,
                live.iter()
                    .map(|(_, n, _)| (*n, Some(self.qualifier.as_str()))),
            )
        };
        for k in &self.keys {
            match resolve(k)? {
                Some(i) if live[i].0 == *pk => {}
                _ => return Ok(None),
            }
        }
        let projection: Vec<(ColumnId, String, DataType)> = match &self.items {
            None => live
                .iter()
                .map(|(id, n, dt)| (*id, (*n).to_owned(), *dt))
                .collect(),
            Some(items) => {
                let mut out = Vec::with_capacity(items.len());
                for (col, alias) in items {
                    let Some(i) = resolve(col)? else {
                        return Ok(None);
                    };
                    let (id, name, dt) = live[i];
                    out.push((id, alias.clone().unwrap_or_else(|| name.to_owned()), dt));
                }
                out
            }
        };
        if let Some(col) = &self.order_key {
            let hits = order_output_hits(col, projection.iter().map(|(_, n, _)| n.as_str()));
            let ordered_by_key = if hits.is_empty() {
                resolve(col)?.is_some_and(|i| live[i].0 == *pk)
            } else {
                hits.iter().all(|&s| projection[s].0 == *pk)
            };
            if !ordered_by_key {
                return Ok(None);
            }
        }
        Ok(Some(ResolvedLookup {
            key: *pk,
            projection,
        }))
    }
}

/// The key and value of a `key = <literal>` filter on `def`'s one-column primary key, by the
/// same shape and name rules as [`KeyLookup`] (`UPDATE`/`DELETE` of one row by key). `None`
/// for any other filter, a `NULL` or a value of another type.
#[must_use]
pub fn point_key<'f>(
    def: &TableDef,
    filter: &'f SqlExpr,
) -> Option<(ColumnId, &'f rizzdb_core::Value)> {
    let [pk] = def.primary_key.as_slice() else {
        return None;
    };
    let SqlExpr::Cmp(CmpOp::Eq, lhs, rhs) = filter else {
        return None;
    };
    let (col, value) = match (lhs.as_ref(), rhs.as_ref()) {
        (SqlExpr::Column(c), SqlExpr::Literal(v)) | (SqlExpr::Literal(v), SqlExpr::Column(c)) => {
            (c, v)
        }
        _ => return None,
    };
    let i = resolve_named(
        col,
        def.live_columns()
            .map(|(_, c)| (c.name.as_str(), Some(def.name.as_str()))),
    )
    .ok()??;
    let (id, c) = def.live_columns().nth(i)?;
    (id == *pk && !matches!(value, rizzdb_core::Value::Null) && c.data_type.admits(value))
        .then_some((id, value))
}

/// `col = arg` (either side), with `arg` a literal or a parameter.
fn equality(e: &SqlExpr) -> Option<(&ColRef, SqlArg)> {
    let SqlExpr::Cmp(CmpOp::Eq, lhs, rhs) = e else {
        return None;
    };
    match (lhs.as_ref(), rhs.as_ref()) {
        (SqlExpr::Column(c), other) | (other, SqlExpr::Column(c)) => Some((c, arg(other)?)),
        _ => None,
    }
}

fn arg(e: &SqlExpr) -> Option<SqlArg> {
    match e {
        SqlExpr::Param(i) => Some(SqlArg::Param(*i)),
        SqlExpr::Literal(v) => Some(SqlArg::Literal(v.clone())),
        _ => None,
    }
}

/// The equalities of an `OR` tree of `col = arg`, all naming the same reference.
fn equalities(e: &SqlExpr, keys: &mut Vec<ColRef>, args: &mut Vec<SqlArg>) -> Option<()> {
    if let SqlExpr::Or(a, b) = e {
        equalities(a, keys, args)?;
        return equalities(b, keys, args);
    }
    let (col, a) = equality(e)?;
    match keys.first() {
        None => keys.push(col.clone()),
        Some(first) if first == col => {}
        Some(_) => return None,
    }
    args.push(a);
    Some(())
}

/// `(col, is_lower, inclusive, arg)` of one range comparison `col <op> arg` (either side).
fn bound(e: &SqlExpr) -> Option<(&ColRef, bool, bool, SqlArg)> {
    let SqlExpr::Cmp(op, lhs, rhs) = e else {
        return None;
    };
    let (col, a, flipped) = match (lhs.as_ref(), rhs.as_ref()) {
        (SqlExpr::Column(c), other) => (c, arg(other)?, false),
        (other, SqlExpr::Column(c)) => (c, arg(other)?, true),
        _ => return None,
    };
    let (lower, inclusive) = match (op, flipped) {
        (CmpOp::Ge, false) | (CmpOp::Le, true) => (true, true),
        (CmpOp::Gt, false) | (CmpOp::Lt, true) => (true, false),
        (CmpOp::Le, false) | (CmpOp::Ge, true) => (false, true),
        (CmpOp::Lt, false) | (CmpOp::Gt, true) => (false, false),
        _ => return None,
    };
    Some((col, lower, inclusive, a))
}

fn range(filter: &SqlExpr) -> Option<(Vec<ColRef>, KeyArgs)> {
    let end = |inclusive: bool, a: SqlArg| {
        if inclusive {
            ArgBound::Included(a)
        } else {
            ArgBound::Excluded(a)
        }
    };
    if let SqlExpr::And(a, b) = filter {
        let (c1, lo1, inc1, a1) = bound(a)?;
        let (c2, lo2, inc2, a2) = bound(b)?;
        if lo1 == lo2 {
            return None;
        }
        let (lower, upper) = if lo1 {
            (end(inc1, a1), end(inc2, a2))
        } else {
            (end(inc2, a2), end(inc1, a1))
        };
        return Some((
            vec![c1.clone(), c2.clone()],
            KeyArgs::Range { lower, upper },
        ));
    }
    let (c, lower, inclusive, a) = bound(filter)?;
    let (lo, hi) = if lower {
        (end(inclusive, a), ArgBound::Unbounded)
    } else {
        (ArgBound::Unbounded, end(inclusive, a))
    };
    Some((
        vec![c.clone()],
        KeyArgs::Range {
            lower: lo,
            upper: hi,
        },
    ))
}
