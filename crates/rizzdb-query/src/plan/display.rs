//! Plan mutation helpers and human-readable `EXPLAIN` formatting (`Display` for [`Plan`]).

use std::fmt;
use std::ops::Bound;

use rizzdb_core::{ColumnId, Result, TableDef, Value};

use crate::{BoundExpr, Order};

use super::pk_keyset::{row_scan, usable_conjuncts};
use super::{ExtremeSource, Plan, Scan, full_scan, position_name};

impl Plan {
    /// The same plan on the row store (the automatic fallback).
    ///
    /// # Errors
    ///
    /// As the planner's key range (unreachable in practice: the plan's literals were admitted
    /// by their columns when it was built).
    pub fn on_rows(&self) -> Result<Self> {
        let conjuncts = usable_conjuncts(&self.def, self.query.filter.as_ref());
        // A column-primary table falls back to its table-columns scan unless the key answers
        // (a point or a range).
        let scan = match row_scan(&self.def, &self.query, &conjuncts, &|| None)? {
            Scan::RowFull => {
                full_scan(&self.def, self.query.filter.as_ref()).unwrap_or(Scan::RowFull)
            }
            scan => scan,
        };
        Ok(Self {
            scan,
            needed: self.query.needed_columns(),
            residual: self.query.filter.clone(),
            ..self.clone()
        })
    }

    fn column_name(&self, c: ColumnId) -> &str {
        &self.def.columns[c.index()].name
    }

    fn expr(&self, e: &BoundExpr) -> String {
        expr_text(&self.def, e)
    }

    fn bound(b: &Bound<Value>, lower: bool) -> String {
        match (b, lower) {
            (Bound::Unbounded, true) => "(-∞".to_owned(),
            (Bound::Unbounded, false) => "+∞)".to_owned(),
            (Bound::Included(v), true) => format!("[{}", literal(v)),
            (Bound::Excluded(v), true) => format!("({}", literal(v)),
            (Bound::Included(v), false) => format!("{}]", literal(v)),
            (Bound::Excluded(v), false) => format!("{})", literal(v)),
        }
    }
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

impl fmt::Display for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut lines = Vec::new();
        let q = &self.query;
        if let Some(n) = q.limit {
            lines.push(format!("Limit {n}"));
        }
        if !q.order_by.is_empty() {
            let keys: Vec<String> = q
                .order_by
                .iter()
                .map(|(i, o)| {
                    let dir = if *o == Order::Desc { "desc" } else { "asc" };
                    format!("{} {dir}", q.output[*i].0)
                })
                .collect();
            lines.push(format!("Sort [{}]", keys.join(", ")));
        }
        if q.is_aggregate() {
            let groups: Vec<&str> = q.group_by.iter().map(|c| self.column_name(*c)).collect();
            let aggs: Vec<&str> = q.output[q.group_by.len()..]
                .iter()
                .map(|(n, _)| n.as_str())
                .collect();
            lines.push(format!(
                "HashAggregate group=[{}] aggs=[{}]",
                groups.join(", "),
                aggs.join(", ")
            ));
        } else {
            let cols: Vec<&str> = q.output.iter().map(|(n, _)| n.as_str()).collect();
            lines.push(format!("Project [{}]", cols.join(", ")));
        }
        // The filter that runs after the scan (an exact index scan answers its conjunct).
        if let Some(filter) = &self.residual {
            lines.push(format!("Filter {}", self.expr(filter)));
        }
        let table = &self.def.name;
        lines.push(match &self.scan {
            Scan::RowPoint { key } => format!("RowPointLookup {table} key={}", literal(key)),
            Scan::RowPoints { keys } => {
                let shown: Vec<String> = keys.iter().take(8).map(literal).collect();
                let more = match keys.len().saturating_sub(8) {
                    0 => String::new(),
                    n => format!(", ... {n} more"),
                };
                format!("RowPointLookup {table} keys=[{}{more}]", shown.join(", "))
            }
            Scan::RowRange {
                lower, upper, keep, ..
            } => {
                let keep_part = match keep {
                    rizzdb_txn::IndexKeep::All => String::new(),
                    rizzdb_txn::IndexKeep::First { n, .. } => format!(", keep=first({n})"),
                    rizzdb_txn::IndexKeep::Last { n, .. } => format!(", keep=last({n})"),
                };
                format!(
                    "RowRangeScan {table} range={}, {}{keep_part}",
                    Self::bound(lower, true),
                    Self::bound(upper, false),
                )
            }
            Scan::RowFull => format!("RowScan {table}"),
            Scan::Bitmap { conds, estimate } => {
                let conds: Vec<String> = conds
                    .iter()
                    .map(|cond| {
                        let values: Vec<String> = cond.values.iter().map(literal).collect();
                        format!(
                            "{} in ({})",
                            position_name(&self.def, &cond.index, cond.position),
                            values.join(", ")
                        )
                    })
                    .collect();
                let estimate = estimate.map_or(String::new(), |n| format!(" est={n}"));
                format!("BitmapScan {}{estimate}", conds.join(" ∧ "))
            }
            Scan::OrderedIndex {
                index,
                eq,
                lower,
                upper,
                keep,
                ..
            } => {
                let eq: Vec<String> = eq.iter().map(literal).collect();
                let keep = match keep {
                    rizzdb_txn::IndexKeep::All => "all".to_owned(),
                    rizzdb_txn::IndexKeep::First { n, .. } => format!("first({n})"),
                    rizzdb_txn::IndexKeep::Last { n, .. } => format!("last({n})"),
                };
                format!(
                    "OrderedIndex {} eq=({}) range={}, {} keep={keep}",
                    index.name,
                    eq.join(", "),
                    Self::bound(lower, true),
                    Self::bound(upper, false)
                )
            }
            Scan::OrderedIndexIn {
                index,
                lead_values,
                eq_tail,
                lower,
                upper,
                keep,
                ..
            } => {
                let shown: Vec<String> = lead_values.iter().take(8).map(literal).collect();
                let more = match lead_values.len().saturating_sub(8) {
                    0 => String::new(),
                    n => format!(", ... {n} more"),
                };
                let eq_tail: Vec<String> = eq_tail.iter().map(literal).collect();
                let keep = match keep {
                    rizzdb_txn::IndexKeep::All => "all".to_owned(),
                    rizzdb_txn::IndexKeep::First { n, .. } => format!("first({n})"),
                    rizzdb_txn::IndexKeep::Last { n, .. } => format!("last({n})"),
                };
                format!(
                    "OrderedIndexIn {} lead=({}{more}) eq=({}) range={}, {} keep={keep}",
                    index.name,
                    shown.join(", "),
                    eq_tail.join(", "),
                    Self::bound(lower, true),
                    Self::bound(upper, false)
                )
            }
            Scan::TableColumns {
                pushdown,
                text_pushdown,
            } if pushdown.is_empty() && text_pushdown.is_empty() => {
                format!("TableColumnsScan {table}")
            }
            Scan::TableColumns {
                pushdown,
                text_pushdown,
            } => {
                let mut preds: Vec<String> = pushdown
                    .iter()
                    .map(|r| {
                        format!(
                            "{} in {}, {}",
                            self.column_name(r.column),
                            Self::bound(&r.lower, true),
                            Self::bound(&r.upper, false)
                        )
                    })
                    .collect();
                for tf in text_pushdown {
                    let op = if tf.negated { "NOT LIKE" } else { "LIKE" };
                    preds.push(format!(
                        "{} {op} '{}'",
                        self.column_name(tf.column),
                        tf.pattern_text
                    ));
                }
                format!("TableColumnsScan {table} pushdown={}", preds.join(" AND "))
            }
            Scan::Empty => format!("Empty {table}"),
            Scan::IndexExtremes { sources } => {
                let items: Vec<String> = sources
                    .iter()
                    .zip(&q.aggs)
                    .map(|(src, agg)| {
                        let fn_name = if agg.func == crate::AggFunc::Max {
                            "max"
                        } else {
                            "min"
                        };
                        let col_name = agg.column.map_or("*", |c| self.column_name(c));
                        match src {
                            ExtremeSource::Pk { .. } => format!("{fn_name}({col_name}) <- pk"),
                            ExtremeSource::OrderedIndex { index, .. } => {
                                format!("{fn_name}({col_name}) <- {}", index.name)
                            }
                        }
                    })
                    .collect();
                format!("IndexExtremes {table} [{}]", items.join(", "))
            }
        });
        if self.forced {
            let last = lines.len() - 1;
            lines[last].push_str(" (forced)");
        }
        for (depth, line) in lines.iter().enumerate() {
            writeln!(f, "{}{line}", "  ".repeat(depth))?;
        }
        Ok(())
    }
}
