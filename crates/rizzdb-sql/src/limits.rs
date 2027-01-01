//! The SQL frontend's limits: one table of bounds and one check (docs/internals/sql-and-types.md).
//!
//! Every bound the lexer, parser, describer and binder enforce on a statement's shape is a
//! [`Limit`]; [`Limit::max`] is the table, and [`Limit::check`] is the only place a limit is
//! compared and its error worded. The limits keep every recursive walk, and the drop of every
//! tree, within a small stack, and keep the work a statement can ask for proportional to its
//! text (cf. SQLite's `SQLITE_MAX_*` and PostgreSQL's `check_stack_depth()`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use rizzdb_core::{Error, Result};

/// One bound on a statement's shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limit {
    /// Lexical tokens in one statement (~24 MiB of tokens without a query memory pool; the
    /// pool tightens it when one is active).
    Tokens,
    /// Bytes of one identifier, quoted or not.
    IdentBytes,
    /// The highest positional parameter (`$n`).
    ParamIndex,
    /// Nesting of parenthesised and recursive expression syntax.
    ExprDepth,
    /// Height of one expression tree, counting left-deep operator chains and nested
    /// parentheses together.
    TreeDepth,
    /// Operators in one unparenthesised chain of `+ -` or of `* /`.
    ArithChain,
    /// Expression nodes in one statement (admits `IN` / `OR` lists of ~20,000 items).
    AstNodes,
    /// Columns of one table, scope, projection, key, `VALUES` row or `RETURNING` list
    /// (PostgreSQL's `MaxTupleAttributeNumber`; keeps counts within `i16`).
    Columns,
    /// `UNIQUE`, `CHECK` and `FOREIGN KEY` constraints of one `CREATE TABLE`.
    TableConstraints,
    /// `WITH` definitions in one statement, nested ones included.
    Ctes,
    /// Joins (comma joins included) in one `FROM` clause after its first table (SQLite's 64
    /// tables per join): bounds the left-deep join trees every later pass walks.
    Joins,
    /// Named `WINDOW` definitions in one `SELECT` clause.
    Windows,
}

impl Limit {
    /// Every limit, for sweeps over the table.
    pub const ALL: [Limit; 12] = [
        Limit::Tokens,
        Limit::IdentBytes,
        Limit::ParamIndex,
        Limit::ExprDepth,
        Limit::TreeDepth,
        Limit::ArithChain,
        Limit::AstNodes,
        Limit::Columns,
        Limit::TableConstraints,
        Limit::Ctes,
        Limit::Joins,
        Limit::Windows,
    ];

    /// The largest accepted value.
    pub const fn max(self) -> usize {
        match self {
            Limit::Tokens => 524_288,
            Limit::IdentBytes => 256,
            Limit::ParamIndex => 32_767,
            Limit::ExprDepth => 64,
            Limit::TreeDepth => 257,
            Limit::ArithChain => 256,
            Limit::AstNodes => 131_072,
            Limit::Columns | Limit::TableConstraints => 1_600,
            Limit::Ctes | Limit::Joins | Limit::Windows => 64,
        }
    }

    /// What the limit counts, as the error words it.
    const fn what(self) -> &'static str {
        match self {
            Limit::Tokens => "token limit",
            Limit::IdentBytes => "length",
            Limit::ParamIndex => "parameter index",
            Limit::ExprDepth | Limit::TreeDepth => "depth",
            Limit::ArithChain => "operator chain",
            Limit::AstNodes => "complexity",
            Limit::Columns => "column limit",
            Limit::TableConstraints => "constraint limit",
            Limit::Ctes => "CTE count",
            Limit::Joins => "join count",
            Limit::Windows => "window definition count",
        }
    }

    const fn unit(self) -> &'static str {
        match self {
            Limit::IdentBytes => " bytes",
            Limit::AstNodes => " nodes",
            Limit::ArithChain => " operators",
            _ => "",
        }
    }

    /// Fails when `n` exceeds the limit; `subject` names what was counted ("SELECT list",
    /// "query").
    pub fn check(self, n: usize, subject: impl FnOnce() -> String) -> Result<()> {
        self.check_at(n, self.max(), subject)
    }

    /// [`Limit::check`] against a tighter `max` (the token limit under a query memory pool).
    pub fn check_at(self, n: usize, max: usize, subject: impl FnOnce() -> String) -> Result<()> {
        if n <= max {
            return Ok(());
        }
        let kind = match self {
            Limit::Tokens => rizzdb_core::QueryErrorKind::TokenLimitExceeded,
            _ => rizzdb_core::QueryErrorKind::Syntax,
        };
        Err(Error::InvalidQuery {
            kind,
            message: format!(
                "{} exceeds maximum {} ({max}{})",
                subject(),
                self.what(),
                self.unit()
            ),
        })
    }
}

/// [`Limit::Tokens`].
pub const MAX_TOKENS: usize = Limit::Tokens.max();
/// [`Limit::ExprDepth`].
pub const MAX_EXPR_DEPTH: usize = Limit::ExprDepth.max();
/// [`Limit::TreeDepth`].
pub const MAX_TREE_DEPTH: usize = Limit::TreeDepth.max();
/// [`Limit::ArithChain`].
pub const MAX_ARITH_CHAIN: usize = Limit::ArithChain.max();
/// [`Limit::AstNodes`].
pub const MAX_AST_NODES: usize = Limit::AstNodes.max();
/// [`Limit::Columns`].
pub const MAX_COLUMNS: usize = Limit::Columns.max();
/// [`Limit::TableConstraints`].
pub const MAX_TABLE_CONSTRAINTS: usize = Limit::TableConstraints.max();
/// [`Limit::Ctes`].
pub const MAX_CTES: usize = Limit::Ctes.max();
/// [`Limit::Joins`].
pub const MAX_JOINS: usize = Limit::Joins.max();
/// [`Limit::Windows`].
pub const MAX_WINDOWS: usize = Limit::Windows.max();

#[cfg(test)]
mod tests {
    use super::Limit;
    use crate::parser::{SqlExpr, parse_sql};
    use rizzdb_core::{Error, Value};

    /// The error tail every violation of `limit` ends with.
    fn tail(limit: Limit) -> String {
        match limit.check(usize::MAX, String::new) {
            Err(Error::InvalidQuery { message, .. }) => message,
            other => panic!("{limit:?}: {other:?}"),
        }
    }

    fn violates(sql: &str, limit: Limit) -> bool {
        matches!(parse_sql(sql), Err(Error::InvalidQuery { message, .. }) if message.ends_with(&tail(limit)))
    }

    /// A statement of shape `n` for `limit`: `n` = `max` is accepted by that limit, `max + 1`
    /// is not.
    fn statement(limit: Limit, n: usize) -> String {
        let list = |item: &str, n: usize| vec![item; n].join(", ");
        match limit {
            // `n` tokens: `SELECT` and `n - 1` more.
            Limit::Tokens => format!("SELECT {}", "( ".repeat(n - 1)),
            Limit::IdentBytes => format!("SELECT {} FROM t", "a".repeat(n)),
            Limit::ParamIndex => format!("SELECT ${n}"),
            // The projection and its literal are two levels, each parenthesis another.
            Limit::ExprDepth => format!("SELECT {}1{}", "(".repeat(n - 2), ")".repeat(n - 2)),
            // A chain of `k` additions is `k + 1` high; each `NOT` around it adds one.
            Limit::TreeDepth => {
                let ops = (n - 1).min(Limit::ArithChain.max());
                let nots = n - 1 - ops;
                format!("SELECT {}1{}", "NOT ".repeat(nots), " + 1".repeat(ops))
            }
            Limit::ArithChain => format!("SELECT 1{}", " + 1".repeat(n)),
            // `IN` of `k` items is `k` equalities, `k - 1` disjunctions and its `k` leaves.
            Limit::AstNodes => format!("SELECT x IN ({})", list("1", n)),
            Limit::Columns => format!("SELECT {}", list("1", n)),
            Limit::TableConstraints => {
                format!("CREATE TABLE t (a INT, {})", list("CHECK (a > 0)", n))
            }
            Limit::Ctes => {
                let ctes: Vec<String> = (0..n).map(|i| format!("c{i} AS (SELECT 1)")).collect();
                format!("WITH {} SELECT 1", ctes.join(", "))
            }
            Limit::Joins => format!("SELECT 1 FROM {}", list("t", n + 1)),
            Limit::Windows => {
                let wins: Vec<String> = (0..n).map(|i| format!("w{i} AS ()")).collect();
                format!("SELECT 1 FROM t WINDOW {}", wins.join(", "))
            }
        }
    }

    /// Every limit holds at its maximum and fails cleanly, naming itself, one past it. For
    /// shapes whose count is not one syntax element per unit, the boundary is found by search
    /// and must still be reported by that limit.
    #[test]
    fn every_limit_holds_at_its_maximum_and_fails_one_past_it() {
        for limit in Limit::ALL {
            let max = limit.max();
            match limit {
                Limit::AstNodes | Limit::TreeDepth => {
                    let (mut lo, mut hi) = (1, max + 2);
                    assert!(violates(&statement(limit, hi), limit), "{limit:?} at {hi}");
                    while hi - lo > 1 {
                        let mid = lo + (hi - lo) / 2;
                        if violates(&statement(limit, mid), limit) {
                            hi = mid;
                        } else {
                            lo = mid;
                        }
                    }
                    assert!(lo <= max, "{limit:?}: accepted {lo} past {max}");
                }
                _ => {
                    assert!(
                        !violates(&statement(limit, max), limit),
                        "{limit:?} at {max}"
                    );
                    assert!(
                        violates(&statement(limit, max + 1), limit),
                        "{limit:?} past {max}"
                    );
                }
            }
        }
    }

    /// Subqueries nest within the expression depth, so the trees they own (which drop
    /// recursively, one subquery per level) are bounded too.
    #[test]
    fn subquery_nesting_counts_toward_the_expression_depth() {
        let nested = |k: usize| format!("SELECT {}1{}", "(SELECT ".repeat(k), ")".repeat(k));
        assert!(parse_sql(&nested(8)).is_ok());
        assert!(violates(&nested(Limit::ExprDepth.max()), Limit::ExprDepth));
    }

    /// Dropping an expression takes the same stack however tall the tree: a left-deep chain
    /// of a million `AND`s drops on a 64 KiB thread.
    #[test]
    #[allow(clippy::disallowed_methods)] // a small explicit stack is the point of the test
    fn a_million_node_expression_drops_on_a_small_stack() {
        let deep = (0..1_000_000).fold(SqlExpr::Literal(Value::Bool(true)), |acc, _| {
            SqlExpr::And(Box::new(acc), Box::new(SqlExpr::Literal(Value::Bool(true))))
        });
        std::thread::Builder::new()
            .stack_size(64 * 1024)
            .spawn(move || drop(deep))
            .expect("spawn")
            .join()
            .expect("drop must not overflow a 64 KiB stack");
    }

    /// Window frame bound offset expressions and `WINDOW` inheritance chains must obey
    /// [`Limit::ExprDepth`] and [`Limit::Windows`] instead of overflowing the stack.
    #[test]
    fn window_frame_bound_and_named_window_inheritance_respect_limits() {
        let nested_frame = format!(
            "SELECT {}1 PRECEDING{}",
            "f() OVER (ROWS ".repeat(200),
            ") PRECEDING".repeat(200),
        );
        assert!(
            violates(&nested_frame, Limit::ExprDepth),
            "deeply nested window frame bounds must hit Limit::ExprDepth"
        );

        let too_many_windows: Vec<String> = (0..=Limit::Windows.max())
            .map(|i| {
                if i == Limit::Windows.max() {
                    format!("w{i} AS (ORDER BY a)")
                } else {
                    format!("w{i} AS (w{})", i + 1)
                }
            })
            .collect();
        let win_sql = format!(
            "SELECT ROW_NUMBER() OVER w0 FROM t WINDOW {}",
            too_many_windows.join(", ")
        );
        assert!(
            violates(&win_sql, Limit::Windows),
            "WINDOW clause past Limit::Windows must fail cleanly"
        );
    }

    #[test]
    fn depth_10_000_sql_parsing_binding_and_drop_never_overflow_stack() {
        let depth = 10_000usize;
        let cases = [
            (
                "nested parens",
                format!("SELECT {}1{}", "(".repeat(depth), ")".repeat(depth)),
            ),
            ("NOT chain", format!("SELECT {}true", "NOT ".repeat(depth))),
            (
                "nested CASE",
                format!(
                    "SELECT {}1{}",
                    "CASE WHEN true THEN ".repeat(depth),
                    " END".repeat(depth)
                ),
            ),
            (
                "binary + chain",
                format!("SELECT 1{}", " + 1".repeat(depth)),
            ),
            (
                "nested subqueries",
                format!("SELECT {}1{}", "(SELECT ".repeat(depth), ")".repeat(depth)),
            ),
        ];
        for (label, sql) in cases {
            let res = parse_sql(&sql);
            assert!(
                matches!(res, Err(Error::InvalidQuery { .. })),
                "{label} (depth={depth}) must fail cleanly with InvalidQuery, got {res:?}"
            );
        }

        // Programmatic 10,000-deep `SqlExpr` passed directly into `SqlBinder` must fail via
        // `DepthBudget`, and a 10,000-deep `TypedExpr` must drop iteratively on a 64 KiB stack.
        struct EmptyCatalog;
        impl crate::CatalogLookup for EmptyCatalog {
            fn table_id(
                &self,
                name: &rizzdb_core::ParsedObjectName,
            ) -> rizzdb_core::Result<rizzdb_core::TableId> {
                Err(Error::UnknownTableName {
                    name: name.display_sql(),
                })
            }

            fn table_def(
                &self,
                table: rizzdb_core::TableId,
            ) -> rizzdb_core::Result<alloc::sync::Arc<rizzdb_core::TableDef>> {
                Err(Error::UnknownTable { table })
            }
        }
        let deep_sql = (0..depth).fold(SqlExpr::Literal(Value::Bool(true)), |acc, _| {
            SqlExpr::Not(Box::new(acc))
        });
        let mut binder = crate::ir::SqlBinder::new(&EmptyCatalog, crate::ir::BindMode::Strict);
        let mut scope = crate::ir::BindScope::new(crate::ir::ScopeId(0));
        let bind_res = binder.bind_expr_lent(&deep_sql, &mut scope, &mut []);
        assert!(
            matches!(bind_res, Err(Error::InvalidQuery { ref message, .. }) if message.contains("depth")),
            "10k-deep programmatic SqlExpr must hit binder DepthBudget, got {bind_res:?}"
        );

        let deep_typed = (0..depth).fold(
            crate::ir::TypedExpr::Literal(
                Value::Bool(true),
                crate::ir::ExprType::Known(rizzdb_core::DataType::Bool),
            ),
            |acc, _| crate::ir::TypedExpr::Not(Box::new(acc)),
        );
        #[allow(clippy::disallowed_methods)]
        std::thread::Builder::new()
            .stack_size(64 * 1024)
            .spawn(move || {
                drop(deep_sql);
                drop(deep_typed);
            })
            .expect("spawn")
            .join()
            .expect("10k-deep SqlExpr and TypedExpr must drop on a 64 KiB stack");
    }
}
