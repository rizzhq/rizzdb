//! What the facet planner shares with the row reads it chooses: bitmap conditions and index
//! positions, the text of expressions and values in `explain_facets`, bound intersection and
//! expression simplification (ADR-0010).

use std::fmt::Write as _;
use std::ops::Bound;

use rizzdb_core::{ColumnId, DataType, IndexDef, TableDef, Value};

use crate::ast::InList;
use crate::{BoundExpr, CmpOp, Order};

/// One condition of a facet query's bitmap read: rows whose value at an unbanded position
/// of a bitmap index is any of `values`.
#[derive(Clone, Debug, PartialEq)]
pub struct BitmapCond {
    /// The index.
    pub index: IndexDef,
    /// Its position holding the column: unbanded, or banded for a range's bands (ADR-0044;
    /// `values` are then band numbers).
    pub position: u8,
    /// The values (OR).
    pub values: Vec<Value>,
}

/// How `explain` names position `p` of `index`: the index's name for a one-column
/// unbanded index, else `name[p] column` with ` bands(n)` (its band count) at a banded position.
pub(crate) fn position_name(def: &TableDef, index: &IndexDef, p: u8) -> String {
    if index.is_plain_bitmap() {
        return index.name.clone();
    }
    let Some(position) = index.bitmap_positions().get(usize::from(p)) else {
        // A condition built by hand over a position the index does not hold (an ordered
        // index): the engine refuses it when the plan runs.
        return format!("{}[{p}]", index.name);
    };
    let mut out = format!(
        "{}[{p}] {}",
        index.name,
        def.columns[position.column.index()].name
    );
    if let Some(b) = &position.bands {
        let _ = write!(out, " bands({})", b.len() + 1);
    }
    out
}

pub(crate) fn literal(v: &Value) -> String {
    v.literal_text()
}

/// A bound expression as `explain` prints it, with `def`'s column names.
pub(crate) fn expr_text(def: &TableDef, e: &BoundExpr) -> String {
    let x = |e: &BoundExpr| expr_text(def, e);
    match e {
        BoundExpr::Column(c, _) => def.columns[c.index()].name.clone(),
        BoundExpr::Literal(v) => literal(v),
        BoundExpr::Cmp(op, a, b) => format!("({} {} {})", x(a), op.symbol(), x(b)),
        BoundExpr::And(a, b) => format!("({} AND {})", x(a), x(b)),
        BoundExpr::Or(a, b) => format!("({} OR {})", x(a), x(b)),
        BoundExpr::Not(a) => format!("(NOT {})", x(a)),
        BoundExpr::IsNull(a) => format!("({} IS NULL)", x(a)),
        BoundExpr::Like {
            expr,
            pattern,
            negated,
        } => {
            let op = if *negated { "NOT LIKE" } else { "LIKE" };
            format!("({} {op} {})", x(expr), x(pattern))
        }
        BoundExpr::InList(list) => {
            let shown = crate::ast::InList::SHOWN;
            let mut items: Vec<String> = list.values().iter().take(shown).map(literal).collect();
            if list.has_null() {
                items.push("NULL".to_owned());
            }
            if list.values().len() > shown {
                items.push(format!("... {} values", list.values().len()));
            }
            format!(
                "({} IN ({}))",
                def.columns[list.column().index()].name,
                items.join(", ")
            )
        }
    }
}

/// The column and values of a top-level conjunct that is an equality, or an `OR` tree of
/// equalities on one column, each with a non-NULL literal its column's type admits; `None`
/// otherwise.
pub(crate) fn equality_condition(def: &TableDef, e: &BoundExpr) -> Option<(ColumnId, Vec<Value>)> {
    // A list is of non-NULL literals its column's type admits (`simplify_expr`); with a
    // NULL it is no condition here, as the `OR` with `x = NULL` is none.
    if let BoundExpr::InList(list) = e {
        return (!list.has_null() && !list.values().is_empty())
            .then(|| (list.column(), list.values().to_vec()));
    }
    fn leaves<'e>(e: &'e BoundExpr, out: &mut Vec<&'e BoundExpr>) {
        match e {
            BoundExpr::Or(a, b) => {
                leaves(a, out);
                leaves(b, out);
            }
            other => out.push(other),
        }
    }
    let mut parts = Vec::new();
    leaves(e, &mut parts);
    let mut column = None;
    let mut values = Vec::with_capacity(parts.len());
    for part in parts {
        let (c, op, v) = part.as_column_cmp()?;
        let admitted = def
            .columns
            .get(c.index())
            .is_some_and(|d| d.data_type.admits(v));
        if op != CmpOp::Eq || matches!(v, Value::Null) || !admitted || *column.get_or_insert(c) != c
        {
            return None;
        }
        values.push(v.clone());
    }
    Some((column?, values))
}

/// The bitmap index position the planner uses on `c`: the lowest `(index id, position)` that
/// holds `c` **unbanded** (a banded position never answers a predicate on the raw column);
/// never a `Float64` column: a bitmap index holds columns of an index type only
/// (`DataType::is_index_type`, the key types of ADR-0025 decision 3 and ADR-0026;
/// `IndexDef::validate` refuses a `Float64` column), so the check restates that rule.
pub(crate) fn bitmap_index_on<'i>(
    def: &TableDef,
    indexes: &'i [IndexDef],
    c: ColumnId,
) -> Option<(&'i IndexDef, u8)> {
    if matches!(
        def.columns[c.index()].data_type,
        DataType::Float32 | DataType::Float64
    ) {
        return None;
    }
    position_on(indexes, c, false)
}

/// The lowest `(index id, position)` that holds `c` banded (`banded`) or unbanded.
pub(crate) fn position_on(
    indexes: &[IndexDef],
    c: ColumnId,
    banded: bool,
) -> Option<(&IndexDef, u8)> {
    indexes
        .iter()
        .filter(|i| !i.bitmap_positions().is_empty())
        .filter_map(|i| {
            let p = i
                .bitmap_positions()
                .iter()
                .position(|b| b.column == c && b.bands.is_some() == banded)?;
            Some((i, u8::try_from(p).expect("at most 16 positions")))
        })
        .min_by_key(|(i, p)| (i.id, *p))
}

/// The tighter of two lower (`lower = true`) or upper bounds.
pub(crate) fn tighter(a: Bound<Value>, b: Bound<Value>, lower: bool) -> Bound<Value> {
    use Bound::{Excluded, Included, Unbounded};
    match (a, b) {
        (Unbounded, x) | (x, Unbounded) => x,
        (a, b) => {
            let (av, bv) = match (&a, &b) {
                (Included(x) | Excluded(x), Included(y) | Excluded(y)) => (x.clone(), y.clone()),
                _ => unreachable!("bounded"),
            };
            match av.cmp(&bv) {
                std::cmp::Ordering::Equal => {
                    if matches!(a, Excluded(_)) {
                        a
                    } else {
                        b
                    }
                }
                std::cmp::Ordering::Greater => {
                    if lower {
                        a
                    } else {
                        b
                    }
                }
                std::cmp::Ordering::Less => {
                    if lower {
                        b
                    } else {
                        a
                    }
                }
            }
        }
    }
}

/// Checks whether `order` matches the columns of `index` starting at position `m`, either in
/// forward index order (`Some(false)`) or in exact reverse index order (`Some(true)`).
///
/// Each column `m + k` of `index` has its own stored direction (`ordered_desc()[m + k]`):
/// - Forward scan yields column `m + k` as `Desc` iff `idx_desc` is `true`.
/// - Reverse scan yields column `m + k` as `Desc` iff `idx_desc` is `false`.
///
/// For nullable index columns, `key.rs` encodes `NULL_MARK = 0x00` first in `ASC` (`!idx_desc`)
/// and bitwise-inverted `0xFF` last in `DESC` (`idx_desc`). A forward scan therefore yields
/// `NULLS FIRST` iff `!idx_desc`, and a reverse scan yields `NULLS FIRST` iff `idx_desc`.
/// `NOT NULL` columns have no `NULL`s and match either `NULLS FIRST` or `NULLS LAST` (`ADR-0029`).
pub(crate) fn match_ordered_direction(
    def: &TableDef,
    index: &IndexDef,
    m: usize,
    order: &[(ColumnId, Order)],
) -> Option<bool> {
    if order.is_empty() {
        return None;
    }
    let cols = index.ordered_columns();
    let descs = index.ordered_desc();
    let tail = cols.get(m..m + order.len())?;
    if !tail.iter().zip(order).all(|(c, (o, _))| c == o) {
        return None;
    }
    let idx_desc = |k: usize| descs.get(m + k).copied().unwrap_or(false);
    let col_nullable = |c: ColumnId| def.columns[c.index()].nullable;
    let forward = order.iter().enumerate().all(|(k, &(c, o))| {
        let d = idx_desc(k);
        o.is_desc() == d && (!col_nullable(c) || o.nulls_first() == !d)
    });
    if forward {
        return Some(false);
    }
    let reverse = order.iter().enumerate().all(|(k, &(c, o))| {
        let d = idx_desc(k);
        o.is_desc() != d && (!col_nullable(c) || o.nulls_first() == d)
    });
    if reverse {
        return Some(true);
    }
    None
}

/// Simplifies a bound expression under exact 3-valued SQL semantics (ADR-0010).
pub fn simplify_expr(expr: BoundExpr) -> BoundExpr {
    match expr {
        BoundExpr::Column(c, t) => BoundExpr::Column(c, t),
        BoundExpr::Literal(v) => BoundExpr::Literal(v),
        BoundExpr::InList(list) => BoundExpr::InList(list),
        BoundExpr::IsNull(inner) => match simplify_expr(*inner) {
            BoundExpr::Literal(v) => BoundExpr::Literal(Value::Bool(v == Value::Null)),
            other => BoundExpr::IsNull(Box::new(other)),
        },
        BoundExpr::Like {
            expr,
            pattern,
            negated,
        } => {
            let expr = simplify_expr(*expr);
            let pattern = simplify_expr(*pattern);
            match (&expr, &pattern) {
                (BoundExpr::Literal(v), BoundExpr::Literal(p)) => {
                    BoundExpr::Literal(crate::ast::eval_like(v, p, negated))
                }
                _ => BoundExpr::Like {
                    expr: Box::new(expr),
                    pattern: Box::new(pattern),
                    negated,
                },
            }
        }
        BoundExpr::Cmp(op, a, b) => {
            let a = simplify_expr(*a);
            let b = simplify_expr(*b);
            let (op, a, b) = match (a, b) {
                (BoundExpr::Literal(va), BoundExpr::Literal(vb)) => {
                    return match va.sql_cmp(&vb) {
                        None => BoundExpr::Literal(Value::Null),
                        Some(ord) => BoundExpr::Literal(Value::Bool(op.holds(ord))),
                    };
                }
                // Normalize `literal op column` -> `column op.flipped() literal`.
                (BoundExpr::Literal(v), BoundExpr::Column(c, t)) => {
                    (op.flipped(), BoundExpr::Column(c, t), BoundExpr::Literal(v))
                }
                (a, b) => (op, a, b),
            };
            // Exact in 3VL: `""` (and `b""`) is the minimum value of `Text` (`Bytes`), so
            // `col != ''` and `col > ''` agree on NULL, empty, and non-empty values while
            // turning `!=` into a pushable `ValueRange`.
            let op = match (&op, &a, &b) {
                (
                    CmpOp::Ne,
                    BoundExpr::Column(_, DataType::Text),
                    BoundExpr::Literal(Value::Text(s)),
                ) if s.is_empty() => CmpOp::Gt,
                (
                    CmpOp::Ne,
                    BoundExpr::Column(_, DataType::Bytes),
                    BoundExpr::Literal(Value::Bytes(bs)),
                ) if bs.is_empty() => CmpOp::Gt,
                _ => op,
            };
            BoundExpr::Cmp(op, Box::new(a), Box::new(b))
        }
        BoundExpr::Not(inner) => match simplify_expr(*inner) {
            BoundExpr::Literal(Value::Bool(b)) => BoundExpr::Literal(Value::Bool(!b)),
            BoundExpr::Literal(Value::Null) => BoundExpr::Literal(Value::Null),
            // Exact in 3VL: NOT (NOT x) == x.
            BoundExpr::Not(x) => *x,
            // Exact in 3VL: if either side is NULL, both sides yield NULL.
            BoundExpr::Cmp(op, a, b) => simplify_expr(BoundExpr::Cmp(op.negated(), a, b)),
            // De Morgan's laws are exact in 3VL.
            BoundExpr::And(a, b) => simplify_expr(BoundExpr::Or(
                Box::new(BoundExpr::Not(a)),
                Box::new(BoundExpr::Not(b)),
            )),
            BoundExpr::Or(a, b) => simplify_expr(BoundExpr::And(
                Box::new(BoundExpr::Not(a)),
                Box::new(BoundExpr::Not(b)),
            )),
            other => BoundExpr::Not(Box::new(other)),
        },
        BoundExpr::And(a, b) => {
            let a = simplify_expr(*a);
            let b = simplify_expr(*b);
            match (a, b) {
                (BoundExpr::Literal(Value::Bool(false)), _)
                | (_, BoundExpr::Literal(Value::Bool(false))) => {
                    BoundExpr::Literal(Value::Bool(false))
                }
                (BoundExpr::Literal(Value::Bool(true)), x)
                | (x, BoundExpr::Literal(Value::Bool(true))) => x,
                (BoundExpr::Literal(Value::Null), BoundExpr::Literal(Value::Null)) => {
                    BoundExpr::Literal(Value::Null)
                }
                (a, b) if a == b => a,
                (a, b) => BoundExpr::And(Box::new(a), Box::new(b)),
            }
        }
        BoundExpr::Or(a, b) => {
            let a = simplify_expr(*a);
            let b = simplify_expr(*b);
            match (a, b) {
                (BoundExpr::Literal(Value::Bool(true)), _)
                | (_, BoundExpr::Literal(Value::Bool(true))) => {
                    BoundExpr::Literal(Value::Bool(true))
                }
                (BoundExpr::Literal(Value::Bool(false)), x)
                | (x, BoundExpr::Literal(Value::Bool(false))) => x,
                (BoundExpr::Literal(Value::Null), BoundExpr::Literal(Value::Null)) => {
                    BoundExpr::Literal(Value::Null)
                }
                (a, b) if a == b => a,
                (a, b) => match (list_column(&a), list_column(&b)) {
                    // An `OR` of two lists of values of one column is the list of both.
                    (Some(c), Some(c2)) if c == c2 => {
                        let (t, mut values) = list_values(a);
                        values.extend(list_values(b).1);
                        BoundExpr::InList(std::sync::Arc::new(InList::new(c, t, values)))
                    }
                    _ => BoundExpr::Or(Box::new(a), Box::new(b)),
                },
            }
        }
    }
}

impl BitmapCond {
    /// The condition's column.
    ///
    /// # Panics
    ///
    /// Panics if the index holds no bitmap position `position` (an ordered index, or a
    /// position out of range): a condition the planner builds always holds one.
    pub fn column(&self) -> ColumnId {
        self.index.bitmap_positions()[usize::from(self.position)].column
    }

    /// Whether the position is banded (`values` are band numbers, ADR-0044).
    pub fn banded(&self) -> bool {
        self.index.bitmap_positions()[usize::from(self.position)]
            .bands
            .is_some()
    }

    /// The engine's condition.
    pub fn select(&self) -> rizzdb_txn::FacetSelect {
        rizzdb_txn::FacetSelect::new(self.index.id, self.position, self.values.clone())
    }
}

/// Whether an expression is a list of values of one column, and the column: `column =
/// literal` with a NULL or a literal the column's type admits (the planner's rule for a key,
/// an index value and a pushed-down range), or a list.
fn list_column(e: &BoundExpr) -> Option<ColumnId> {
    match e {
        BoundExpr::InList(list) => Some(list.column()),
        BoundExpr::Cmp(CmpOp::Eq, a, b) => match (a.as_ref(), b.as_ref()) {
            (BoundExpr::Column(c, t), BoundExpr::Literal(v))
                if *v == Value::Null || t.admits(v) =>
            {
                Some(*c)
            }
            _ => None,
        },
        _ => None,
    }
}

/// The type and the values (NULL for a NULL in the list) of an expression [`list_column`]
/// names a column for.
fn list_values(e: BoundExpr) -> (DataType, Vec<Value>) {
    match e {
        BoundExpr::InList(list) => {
            let list = std::sync::Arc::unwrap_or_clone(list);
            let (data_type, has_null) = (list.data_type(), list.has_null());
            let mut values = list.into_values();
            if has_null {
                values.push(Value::Null);
            }
            (data_type, values)
        }
        BoundExpr::Cmp(_, a, b) => match (*a, *b) {
            (BoundExpr::Column(_, t), BoundExpr::Literal(v)) => (t, vec![v]),
            _ => unreachable!("a list by `list_column`"),
        },
        _ => unreachable!("a list by `list_column`"),
    }
}
