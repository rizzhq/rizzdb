//! Explicit recursion depth budgets ([`DepthBudget`]) and debug/test obligation drop-bombs
//! ([`DropBomb`]).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use crate::{Error, Result};

/// Default recursion depth budget for SQL expression evaluation, compilation, and AST traversal
/// when a caller does not specify a tighter domain cap.
pub const DEFAULT_RECURSION_DEPTH: usize = 64;

/// Explicit `Copy` recursion depth budget threaded through recursive AST, JSON, and expression
/// evaluators so deeply nested untrusted inputs fail cleanly instead of overflowing the stack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DepthBudget {
    remaining: usize,
    max: usize,
}

impl DepthBudget {
    /// Creates a new depth budget allowing at most `max` nested entries.
    #[inline]
    #[must_use]
    pub const fn new(max: usize) -> Self {
        Self {
            remaining: max,
            max,
        }
    }

    /// Current nesting depth (`max - remaining`).
    #[inline]
    #[must_use]
    pub const fn depth(self) -> usize {
        self.max - self.remaining
    }

    /// Remaining recursion levels before exhaustion.
    #[inline]
    #[must_use]
    pub const fn remaining(self) -> usize {
        self.remaining
    }

    /// Maximum depth configured when this budget was created.
    #[inline]
    #[must_use]
    pub const fn max(self) -> usize {
        self.max
    }

    /// Enters one nested level, returning the decremented budget or [`Error::InvalidQuery`]
    /// when exhausted.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidQuery`] when `self.remaining == 0`.
    #[inline]
    pub fn enter(self, kind: &'static str, context: impl FnOnce() -> String) -> Result<Self> {
        match self.remaining.checked_sub(1) {
            Some(remaining) => Ok(Self {
                remaining,
                max: self.max,
            }),
            None => Err(Error::InvalidQuery {
                kind: crate::QueryErrorKind::Syntax,
                message: format!("{} exceeds maximum {} ({})", context(), kind, self.max),
            }),
        }
    }

    /// Enters one nested level, returning `None` when exhausted so callers can map to a
    /// domain-specific error (such as [`Error::InvalidJson`]) or truncate bounded recursion.
    #[inline]
    #[must_use]
    pub const fn try_enter(self) -> Option<Self> {
        match self.remaining.checked_sub(1) {
            Some(remaining) => Some(Self {
                remaining,
                max: self.max,
            }),
            None => None,
        }
    }
}

/// Debug/test-only state-machine obligation guard (`#[must_use]`).
///
/// When armed, dropping this value outside an active thread unwind panics in debug and test builds
/// (`#[cfg(any(debug_assertions, test))]`) so callers cannot silently abandon staged files,
/// failed flushes, or leases without completing or aborting them. Compiles to a zero-sized no-op
/// in release builds.
#[must_use = "obligation guard must be explicitly completed or disarmed before dropping"]
#[derive(Debug)]
pub struct DropBomb {
    #[cfg(any(debug_assertions, test))]
    armed: bool,
    #[cfg(any(debug_assertions, test))]
    label: &'static str,
}

impl DropBomb {
    /// Creates an armed drop-bomb that must be explicitly disarmed via [`Self::disarm`].
    #[inline]
    pub const fn new(label: &'static str) -> Self {
        #[cfg(not(any(debug_assertions, test)))]
        let _ = label;
        Self {
            #[cfg(any(debug_assertions, test))]
            armed: true,
            #[cfg(any(debug_assertions, test))]
            label,
        }
    }

    /// Creates a disarmed drop-bomb (arm later via [`Self::arm`] once an obligation begins, such
    /// as allocating an on-disk file).
    #[inline]
    pub const fn disarmed(label: &'static str) -> Self {
        #[cfg(not(any(debug_assertions, test)))]
        let _ = label;
        Self {
            #[cfg(any(debug_assertions, test))]
            armed: false,
            #[cfg(any(debug_assertions, test))]
            label,
        }
    }

    /// Arms the drop-bomb so dropping without [`Self::disarm`] panics in debug/test builds.
    #[inline]
    pub fn arm(&mut self) {
        #[cfg(any(debug_assertions, test))]
        {
            self.armed = true;
        }
    }

    /// Disarms the drop-bomb once the obligation has been completed, retired, or explicitly
    /// transferred.
    #[inline]
    pub fn disarm(&mut self) {
        #[cfg(any(debug_assertions, test))]
        {
            self.armed = false;
        }
    }

    /// Whether the drop-bomb is currently armed (always `false` in release non-test builds).
    #[inline]
    #[must_use]
    pub const fn is_armed(&self) -> bool {
        #[cfg(any(debug_assertions, test))]
        {
            self.armed
        }
        #[cfg(not(any(debug_assertions, test)))]
        {
            false
        }
    }
}

impl Drop for DropBomb {
    fn drop(&mut self) {
        #[cfg(all(any(debug_assertions, test), feature = "std"))]
        if self.armed && !std::thread::panicking() {
            panic!(
                "obligation guard `{}` dropped while armed without completing or disarming",
                self.label
            );
        }
        #[cfg(all(any(debug_assertions, test), not(feature = "std")))]
        if self.armed {
            panic!(
                "obligation guard `{}` dropped while armed without completing or disarming",
                self.label
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{DepthBudget, DropBomb};
    use crate::Error;

    #[test]
    fn depth_budget_tracks_depth_and_errors_at_limit() {
        let b0 = DepthBudget::new(2);
        assert_eq!(b0.depth(), 0);
        assert_eq!(b0.remaining(), 2);
        let b1 = b0.enter("nesting", || "root".to_owned()).expect("depth 1");
        assert_eq!(b1.depth(), 1);
        let b2 = b1.enter("nesting", || "mid".to_owned()).expect("depth 2");
        assert_eq!(b2.depth(), 2);
        assert_eq!(b2.try_enter(), None);
        assert!(matches!(
            b2.enter("depth", || "expression".to_owned()),
            Err(Error::InvalidQuery { message, .. }) if message == "expression exceeds maximum depth (2)"
        ));
    }

    #[test]
    fn disarmed_drop_bomb_does_not_panic() {
        let mut bomb = DropBomb::new("test_obligation");
        assert!(bomb.is_armed());
        bomb.disarm();
        assert!(!bomb.is_armed());
        drop(bomb);
    }

    #[test]
    #[should_panic(expected = "obligation guard `unhandled_flush` dropped while armed")]
    fn armed_drop_bomb_panics_on_drop() {
        let _bomb = DropBomb::new("unhandled_flush");
    }

    #[test]
    fn depth_10_000_json_and_ast_paths_never_overflow_stack() {
        let depth = 10_000;
        // 10,000-deep nested JSON objects and arrays fail cleanly without stack overflow.
        let deep_obj = format!("{}1{}", "{\"a\":".repeat(depth), "}".repeat(depth));
        assert!(matches!(
            crate::Json::parse(&deep_obj),
            Err(Error::InvalidJson { .. })
        ));
        assert!(matches!(
            crate::json::JsonTape::parse(&deep_obj),
            Err(Error::InvalidJson { .. })
        ));
        let deep_arr = format!("{}1{}", "[".repeat(depth), "]".repeat(depth));
        assert!(matches!(
            crate::Json::parse(&deep_arr),
            Err(Error::InvalidJson { .. })
        ));

        // Programmatic 10,000-deep `Expr` fails binding cleanly via `DepthBudget` and drops
        // iteratively on a 64 KiB stack without stack overflow.
        let deep_expr = (0..depth).fold(crate::ast::lit(true), |acc, _| !acc);
        let schema = crate::TableDef {
            id: crate::TableId::ZERO,
            name: crate::ObjectName::in_public("t"),
            columns: vec![crate::ColumnDef {
                name: "id".to_owned(),
                data_type: crate::DataType::Int64,
                nullable: false,
            }],
            primary_key: vec![crate::ColumnId::ZERO],
            primary_key_index: Some(crate::IndexId::ZERO),
            storage: Default::default(),
            evolution: Default::default(),
            constraints: Default::default(),
        };
        let bind_res = crate::ast::Query::table("t")
            .filter(deep_expr)
            .bind(&schema);
        assert!(
            matches!(bind_res, Err(Error::InvalidQuery { ref message, .. }) if message.contains("depth")),
            "expected depth error binding 10k-deep Expr, got {bind_res:?}"
        );

        let deep_expr_drop = (0..depth).fold(crate::ast::lit(true), |acc, _| !acc);
        let deep_bound = (0..depth).fold(
            crate::ast::BoundExpr::Literal(crate::Value::Bool(true)),
            |acc, _| crate::ast::BoundExpr::Not(Box::new(acc)),
        );
        #[allow(clippy::disallowed_methods)]
        std::thread::Builder::new()
            .stack_size(64 * 1024)
            .spawn(move || {
                drop(deep_expr_drop);
                drop(deep_bound);
            })
            .expect("spawn")
            .join()
            .expect("10k-deep Expr and BoundExpr must drop on a 64 KiB stack");
    }
}
