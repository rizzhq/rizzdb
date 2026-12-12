---
id: ISS-x22a
title: "Short statements bypass the query memory limit: exponential parser AST and uncapped replace()"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-12
closed: 2026-12-12
---

# ISS-x22a — Short statements bypass the query memory limit: exponential parser AST and uncapped replace()

## Goal

Finding 6 of the [2026-12-12-claude review](../reviews/2026-12-12-claude.md). Three statement shapes escape the memory limit or the statement timeout,
with `--query-memory-limit-mb 64 --statement-timeout-secs 5`:

- **Parser:** `IS [NOT] TRUE/FALSE`, `BETWEEN` and `IN (...)` clone their left operand
  (`crates/rizzdb-sql/src/parser.rs`), while each parenthesis level adds only 1 to
  `MAX_EXPR_DEPTH = 64`, so nesting doubles the AST per level. `SELECT (((true IS TRUE) IS TRUE) ...)`
  nested 20 / 22 / 24 deep (204 / 224 / 244 bytes of SQL) peaked at 826 MiB / 3.1 GiB / 12.3 GiB
  RSS and ran 2 / 8.5 / 33 s; depth 26 exceeds the 15 GiB test host. The memory is not returned
  after the statement ends.
- **`replace()`:** `SELECT length(replace(repeat('a',1000000),'a',repeat('b',4000)))` peaked at
  7.6 GiB before the statement timeout fired; `repeat` is capped at 1 MiB but its output feeds the
  uncapped `replace` (`crates/rizzdb-query/src/sql/expr_eval.rs`).

- **No cancellation between rows:** `SELECT sum(length(replace(repeat('a',1000000),'a',repeat('b',1000)))) FROM h`
  over 20,000 rows ran at 100% CPU for 10 minutes (2 GiB RSS) under the 5 s statement timeout
  until the probe killed the server; the deadline is not checked while scalar expressions are
  evaluated row by row.

One short statement per connection is enough for the OOM killer to take the server.
When this closes, parsing costs O(statement length) (no operand cloning, or a node budget), scalar
string results are capped and charged to `QueryMemoryPool`, and both shapes return a clean error.
Reproducer: `docs/reviews/2026-12-12-claude/server_liveness.py parser-blowup` / `replace-mem`.

## Behavior

- **Parser AST bounds (`crates/rizzdb-sql/src/parser.rs`, `describe.rs`):**
  - Added hard `MAX_AST_NODES = 131_072` node budget tracked across `Parser::enter_depth`,
    `parse_primary`, `parse_or`, `parse_and`, `parse_cmp_tail`, `parse_between`, `parse_in_list`,
    and `parse_quantified_rhs`.
  - Eliminated exponential AST cloning:
    - `IS [NOT] TRUE/FALSE` lowers to single-argument `PG_IS_TRUE`/`PG_IS_NOT_TRUE`/
      `PG_IS_FALSE`/`PG_IS_NOT_FALSE` without cloning `lhs`.
    - `BETWEEN`, `IN (...)`, and `op ANY/ALL(ARRAY[...])` preserve `Cmp`/`And`/`Or` expansion only
      for 1-node leaf operands (`Column`/`Literal`/`Param`, preserving index pushdown); compound
      operands lower to single-evaluation `PG_BETWEEN`, `PG_IN_LIST`, `PG_CMP_ANY_LIST`, and
      `PG_CMP_ALL_LIST` without cloning `lhs`.
- **Scalar string/JSON/array memory bounds (`crates/rizzdb-query/src/sql/expr_eval.rs`):**
  - Added `MAX_SCALAR_STRING_BYTES = 16 MiB` and `reserve_scalar_bytes(bytes)` which checks
    cancellation and reserves transient bytes against the active `QueryMemoryPool` (returning
    `Error::MemoryBudgetExceeded`, `SQLSTATE 53200`) **before** allocating.
  - Replaced uncapped `String::replace` with `bounded_replace`, computing the exact output size in
    a cancellable pre-pass (with early exit on growth overflow) and charging/capping before
    allocating.
  - Applied `reserve_scalar_bytes` / `BudgetGuard` across `REPEAT`, `REPLACE`, `CONCAT`,
    `CONCAT_WS`, `CONCAT_OP`, `LOWER`, `UPPER`, `LEFT`, `RIGHT`, `REVERSE`, `QUOTE_IDENT`,
    `PG_ARRAY`, `PG_ARRAY_SUBQUERY`, `ARRAY_TO_STRING`, and `JSON_BUILD_OBJECT`/`JSONB_BUILD_OBJECT`.
- **Per-row cooperative cancellation:**
  - Added `budget::check_cancel()?` at the entry of `eval_sql_expr_with`, every row of
    `exec_select_with_exprs` and `exec_agg_with_exprs` (removing the 1,024-row skip), and inside
    `bounded_replace` and `like_match_escape`.

## Tests

- `crates/rizzdb-sql/src/parser.rs`: `nested_is_true_between_in_and_any_do_not_blow_up_ast`
  verifying depth-28 `IS TRUE`, depth-24 `BETWEEN`/`IN`/`ANY(ARRAY)`, leaf index-pushdown AST
  preservation, and `MAX_AST_NODES` rejection.
- `crates/rizzdb-server/tests/suite/pgwire_basic.rs`:
  `pgwire_ast_blowup_scalar_memory_and_per_row_cancellation` verifying depth-28 `IS TRUE`, 3VL
  semantics of non-cloning predicates, `replace(repeat('a',1000000),'a',repeat('b',4000))` →
  `53200` without allocating, and per-row `statement_timeout` cancellation (`57014`) + server
  liveness.

## Outcome

Delivered as specified (`scripts/check-closeout.py --pre-push` passed cleanly with 0 warnings):

- Eliminated exponential AST cloning in `crates/rizzdb-sql/src/parser.rs` (`PG_IS_TRUE/FALSE`,
  non-cloning `PG_BETWEEN`/`PG_IN_LIST`/`PG_CMP_ANY_LIST`/`PG_CMP_ALL_LIST` for compound operands,
  plus `MAX_AST_NODES = 131_072`) and wired type/param inference in `describe.rs` and `expr_eval.rs`.
- Added pre-allocation `QueryMemoryPool` reservation and `16 MiB` hard cap (`reserve_scalar_bytes`
  + `bounded_replace`) across all dynamically allocating scalar string/array/JSON functions in
  `crates/rizzdb-query/src/sql/expr_eval.rs`.
- Added per-row and per-expression cooperative cancellation (`budget::check_cancel()?`) across
  `eval_sql_expr_with`, `exec_select_with_exprs`, `exec_agg_with_exprs`, `bounded_replace`, and
  `like_match_escape`.
- Split `eval_scalar_func` into a tiny recursive wrapper + non-recursive `#[inline(never)]`
  `eval_strict_scalar_func(&[Value])` (and marked `eval_cast` `#[inline(never)]`) so deeply
  nested scalar calls (`MAX_EXPR_DEPTH = 64`) use $O(1)$ stack frames for the large function
  dispatch table instead of overflowing the connection thread stack.

