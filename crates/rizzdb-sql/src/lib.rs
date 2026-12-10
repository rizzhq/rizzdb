//! Pure SQL frontend (lexer, parser, metadata describer, binder) and typed [`LogicalPlan`] IR.
//!
//! Depends solely on `rizzdb-core` (never on `rizzdb-txn`, `TableReader`, or sidecar index stores;
//! ADR-0041) so SQL parsing, binding, and logical lowering stay decoupled from physical storage
//! and execution.

pub mod binder;
pub mod describe;
pub(crate) mod lexer;
pub mod logical;
pub mod parser;

use rizzdb_core::ast::{BoundExpr, InList};
use rizzdb_core::{Result, TableDef, TableId, Value};

pub use binder::bind_select;
pub use describe::{
    PreparedDescription, agg_output_type, describe_stmt, infer_expr_type_in_meta,
    rewrite_json_dot_paths,
};
pub use logical::{JoinKind, LogicalPlan, Schema, logical_plan};
pub use parser::{
    AlterTableOp, ColRef, CteDef, InValueSet, JoinClause, MAX_EXPR_DEPTH, OrderItem, OrderTarget,
    SelectItem, SelectStmt, SqlArg, SqlArithOp, SqlExpr, SqlUpdateExpr, Statement, TableRef,
    parse_sql,
};

/// Minimal catalog metadata seam consumed by the SQL binder, describer, and logical planner.
///
/// Implemented by `rizzdb-query`'s `Reader` types; keeps `rizzdb-sql` strictly below storage and
/// transaction crates (ADR-0041).
pub trait CatalogLookup {
    /// Resolves a table name to its [`TableId`].
    fn table_id(&self, name: &str) -> Result<TableId>;
    /// Returns the snapshot's [`TableDef`] for `table`.
    fn table_def(&self, table: TableId) -> Result<TableDef>;
}

/// Folds a list of boolean conjuncts into one left-associated `AND` expression (`None` if empty).
pub fn combine_conjuncts(mut exprs: Vec<BoundExpr>) -> Option<BoundExpr> {
    if exprs.is_empty() {
        return None;
    }
    let first = exprs.remove(0);
    Some(
        exprs
            .into_iter()
            .fold(first, |acc, e| BoundExpr::And(Box::new(acc), Box::new(e))),
    )
}

/// Formats a literal [`Value`] for `EXPLAIN` output.
pub fn literal_text(v: &Value) -> String {
    v.literal_text()
}

/// Formats a [`BoundExpr`] for `EXPLAIN` output using `def`'s column names.
pub fn expr_text(def: &TableDef, e: &BoundExpr) -> String {
    let x = |e: &BoundExpr| expr_text(def, e);
    match e {
        BoundExpr::Column(c, _) => def.columns[c.index()].name.clone(),
        BoundExpr::Literal(v) => literal_text(v),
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
            let shown = InList::SHOWN;
            let mut items: Vec<String> =
                list.values().iter().take(shown).map(literal_text).collect();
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
