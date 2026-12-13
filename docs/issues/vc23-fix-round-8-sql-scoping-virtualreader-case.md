---
id: ISS-vc23
title: "Fix Round 8 SQL scoping, VirtualReader case sensitivity, PK fast-path bounds, TopK BudgetGuard, and Decimal AVG"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-vc23 — Fix Round 8 SQL scoping, VirtualReader case sensitivity, PK fast-path bounds, TopK BudgetGuard, and Decimal AVG

## Goal

Fix all 4 confirmed Round 8 Domain 3 P0 findings plus 2 confirmed P1s:
1. **CTE `pass_through` & `flatten_derived_select` table-function hijack** (`crates/rizzdb-query/src/sql/subquery.rs`): guard `from.table_func.is_some()` in both `pass_through` and `flatten_derived_select` so a CTE with the same name as a table function or its alias never silently replaces `FROM generate_series(...)`.
2. **Derived-table & table-function alias hijacking** (`crates/rizzdb-query/src/sql/subquery.rs`): register materialized derived tables and table functions in `VirtualReader` under fresh internal synthetic table names (`__rizzdb_derived_<id>`) while keeping the SQL correlation name in `TableRef::alias`, so an alias like `(SELECT ...) AS t` never shadows sibling base tables, CTEs, or expression subqueries referencing `t`.
3. **ADR-0058 case-preserving `VirtualReader` lookup** (`crates/rizzdb-query/src/sql/subquery.rs`): remove redundant `.to_ascii_lowercase()` from `VirtualReader::register` and `VirtualReader::table_id` so lowercase CTEs cannot hijack quoted uppercase base tables (`"T"`) and distinct quoted CTEs (`"A"` vs `"a"`) do not overwrite each other.
4. **PK point & `IN`-list fast-path `QueryMemoryPool` metering and cancellation** (`crates/rizzdb-query/src/sql/mod.rs`): enforce `check_cancel()` and `QueryMemoryPool` accounting in `try_exec_pk_select` and `try_exec_pk_in_list` (deduplicating keys via `Key::encode` and chunking `keys.chunks(256)`), and stream `SelectFastPath::InList` directly in `PreparedSql::stream_query` with per-chunk `BudgetGuard`.
5. **P1 fixes**: add `BudgetGuard::release` and use it in `TopKOp` (`crates/rizzdb-query/src/{budget,operators}.rs`) so heap shrinkage never refunds an outer operator's budget; allow `k == 0` with `a_hi != 0` in `div_u256_decimal` (`crates/rizzdb-core/src/types.rs`) so `AVG` over `DECIMAL(38, 0)` with `|SUM| >= 2^128` succeeds instead of returning spurious `NumericOverflow`.

## Outcome

Fixed all 4 Round 8 Domain 3 P0 findings plus the 2 P1 fixes:

- **CTE `pass_through` & `flatten_derived_select` table-function guard** (`crates/rizzdb-query/src/sql/subquery.rs`): both rewrites now decline when `from.table_func.is_some()`, preventing a CTE matching a table function name or alias from replacing `FROM generate_series(...)`.
- **Derived-table & table-function alias isolation** (`crates/rizzdb-query/src/sql/subquery.rs`): added `VirtualReader::register_derived` which registers materialized derived tables and table functions under fresh internal synthetic names (`__rizzdb_derived_<id>`) while keeping the SQL correlation name in `TableRef::alias`, eliminating sibling base-table, CTE, and scalar-subquery shadowing.
- **ADR-0058 case-preserving `VirtualReader` lookup** (`crates/rizzdb-query/src/sql/subquery.rs`): removed redundant `.to_ascii_lowercase()` from `VirtualReader::register` and `VirtualReader::table_id` so quoted identifiers preserve exact case matching `Catalog::table_by_name`.
- **PK point & `IN`-list fast-path `QueryMemoryPool` & cancellation bounds** (`crates/rizzdb-query/src/sql/mod.rs`): added `check_cancel()` and `charge_result`/`check()` to `try_exec_pk_select`, added `try_stream_pk_in_list` (key deduplication via `Key::encode`, 256-key chunking, per-chunk cancellation and metering), and wired `SelectFastPath::InList` streaming into `PreparedSql::stream_query` with per-chunk `BudgetGuard`.
- **P1 hardening**: added `BudgetGuard::release` (`crates/rizzdb-query/src/budget.rs`) and used it in `TopKOp` (`crates/rizzdb-query/src/operators.rs`) so heap eviction shrinkage never over-releases bytes reserved by outer operators; allowed `k == 0` with `a_hi != 0` in `div_u256_decimal` (`crates/rizzdb-core/src/types.rs`) so wide `AVG(DECIMAL(38, 0))` succeeds without spurious `NumericOverflow`.
- **Verification**: added `round_eight_scoping_virtualreader_pk_fast_path_and_decimal_avg` across both `Lsm` and `Column` storage in `crates/rizzdb-query/tests/fast/sql/expressions_cte.rs`; `scripts/check-closeout.py --pre-push` (1,542/1,542 tests) passed.


