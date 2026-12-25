//! Composite keyset bounds: an `OR` conjunct that compares a tuple of key columns with a tuple
//! of values in the key's order (`a > x OR (a = x AND b > y)`, flat or nested, any branch
//! order), read as one side of the key's range.

use rizzdb_core::ast::CmpOp;
use rizzdb_sql::TypedExpr;

use crate::access::{column_cmp, conjuncts};

/// One side of a key's range: the keys past (`above`) or before the tuple of `values` on the
/// key columns from the one after the fixed prefix on, `inclusive` of it. `exact`: the rows
/// in the range are those the conjunct holds for (else the range only contains them).
#[derive(Clone, Debug)]
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
pub(crate) struct Keyset<'f> {
    pub above: bool,
    pub inclusive: bool,
    pub values: Vec<&'f TypedExpr>,
    pub exact: bool,
}

/// The keyset bound one of `ors` gives on the key columns at `slots` (with their `descs`).
pub(crate) fn of<'f>(ors: &'f [TypedExpr], slots: &[usize], descs: &[bool]) -> Option<Keyset<'f>> {
    ors.iter().find_map(|e| {
        let branches: Vec<Vec<&TypedExpr>> = disjuncts(e).into_iter().map(conjuncts).collect();
        parse(slots, descs, 0, None, &branches)
    })
}

fn disjuncts(e: &TypedExpr) -> Vec<&TypedExpr> {
    let mut out = Vec::new();
    let mut stack = vec![e];
    while let Some(e) = stack.pop() {
        match e {
            TypedExpr::Or(a, b) => {
                stack.push(b);
                stack.push(a);
            }
            other => out.push(other),
        }
    }
    out
}

/// The direction of `op` in the order of a column (`desc`): `(above, inclusive)`.
fn direction(op: CmpOp, desc: bool) -> Option<(bool, bool)> {
    match op {
        CmpOp::Gt => Some((!desc, false)),
        CmpOp::Ge => Some((!desc, true)),
        CmpOp::Lt => Some((desc, false)),
        CmpOp::Le => Some((desc, true)),
        CmpOp::Eq | CmpOp::Ne => None,
    }
}

/// The bound `branches` (the `OR`'s branches, each as its conjuncts) give on the key columns
/// from `pos` on, in direction `dir` when one is set.
fn parse<'f>(
    slots: &[usize],
    descs: &[bool],
    pos: usize,
    dir: Option<bool>,
    branches: &[Vec<&'f TypedExpr>],
) -> Option<Keyset<'f>> {
    let (&slot, &desc) = (slots.get(pos)?, descs.get(pos)?);
    if branches.len() == 1 {
        // One branch left after `slots[pos - 1] = v` was taken out: a nested `OR`, or a
        // comparison of the column.
        let conjs = &branches[0];
        for c in conjs {
            if matches!(c, TypedExpr::Or(..)) {
                let sub: Vec<Vec<&TypedExpr>> = disjuncts(c).into_iter().map(conjuncts).collect();
                if let Some(k) = parse(slots, descs, pos, dir, &sub) {
                    return Some(Keyset {
                        exact: k.exact && conjs.len() == 1,
                        ..k
                    });
                }
            }
        }
        for c in conjs {
            if let Some((s, op, v)) = column_cmp(c)
                && s == slot
                && let Some((above, inclusive)) = direction(op, desc)
                && dir.is_none_or(|d| d == above)
            {
                return Some(Keyset {
                    above,
                    inclusive,
                    values: vec![v],
                    exact: conjs.len() == 1,
                });
            }
        }
        return None;
    }
    for (lead, lead_conjs) in branches.iter().enumerate() {
        for lead_e in lead_conjs {
            let Some((s, op, v0)) = column_cmp(lead_e) else {
                continue;
            };
            if s != slot {
                continue;
            }
            let Some((above, lead_inclusive)) = direction(op, desc) else {
                continue;
            };
            if dir.is_some_and(|d| d != above) {
                continue;
            }
            // Every other branch pins the column to the same value; what is left of them
            // bounds the columns after it.
            let mut rest = Vec::with_capacity(branches.len() - 1);
            let pinned = branches.iter().enumerate().all(|(i, b)| {
                if i == lead {
                    return true;
                }
                let at = b.iter().position(|e| {
                    column_cmp(e)
                        .is_some_and(|(s2, op2, v2)| s2 == slot && op2 == CmpOp::Eq && v2 == v0)
                });
                let Some(at) = at else {
                    return false;
                };
                rest.push(
                    b.iter()
                        .enumerate()
                        .filter(|(j, _)| *j != at)
                        .map(|(_, e)| *e)
                        .collect::<Vec<_>>(),
                );
                true
            });
            if !pinned {
                continue;
            }
            let lead_exact = lead_conjs.len() == 1;
            if lead_inclusive {
                return Some(Keyset {
                    above,
                    inclusive: true,
                    values: vec![v0],
                    exact: false,
                });
            }
            if rest.iter().all(|r| !r.is_empty())
                && let Some(tail) = parse(slots, descs, pos + 1, Some(above), &rest)
            {
                let mut values = Vec::with_capacity(1 + tail.values.len());
                values.push(v0);
                values.extend(tail.values);
                return Some(Keyset {
                    above,
                    inclusive: tail.inclusive,
                    values,
                    exact: lead_exact && tail.exact,
                });
            }
            // The rest is not a bound on the next columns: the column's side, its value
            // included, contains the rows.
            return Some(Keyset {
                above,
                inclusive: true,
                values: vec![v0],
                exact: false,
            });
        }
    }
    None
}
