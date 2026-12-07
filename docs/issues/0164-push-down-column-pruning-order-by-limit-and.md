---
id: ISS-0164
title: "Push down column pruning, ORDER BY/LIMIT, and plain WHERE conjuncts in SQL expression evaluator"
status: done
priority: P1
depends: []
created: 2026-12-07
closed: 2026-12-07
---

# ISS-0164 — Push down column pruning, ORDER BY/LIMIT, and plain WHERE conjuncts in SQL expression evaluator

## Goal

Any SQL query containing a computed scalar expression in `SELECT` (such as `SELECT id, sku, name, brand, price_cents / 100 AS price_usd, stock FROM products WHERE stock <= 10 ORDER BY stock ASC, id ASC LIMIT 25`) routes through `expr_eval::exec_scan_with_exprs`, which executes an inner `base_stmt` with `SelectItem::Wildcard` (`SELECT *`), empty `order_by`, and `limit: None, offset: None`. As a result, even when an ordered index on `(stock, id)` exists, the query materializes all matching rows and all table columns into memory before sorting and truncating — exceeding the 128 MiB demo memory budget (`147 MiB`) and failing with an OOM error instead of reading 25 rows in `< 1 ms`. Similarly, `exec_agg_from_rows` uses `SelectItem::Wildcard`, and both paths fail to push down plain `AND` conjuncts when combined with an expression predicate in `WHERE`.

When this issue closes:
- `exec_scan_with_exprs` and `exec_agg_from_rows` prune `base_stmt.items` to only the distinct table columns referenced by `select.items`, `post_filter`, `order_by`, and `group_by` (preserving `Wildcard` only when the query itself selects `*`).
- Both paths split top-level `AND` conjuncts in `WHERE` so plain conjuncts are pushed down into `base_stmt.filter` (enabling index and columnar pushdowns) while only expression conjuncts stay in `post_filter`.
- When `post_filter` is empty, `!select.distinct`, and every `ORDER BY` item resolves to a plain base column (directly, via column alias, or via 1-based ordinal — never a computed expression or alias of one), `exec_scan_with_exprs` pushes `order_by`, `limit`, and `offset` down into `base_stmt` so ordered indexes / PK top-N / Top-N sort run on the base scan and expressions evaluate only on the kept `LIMIT` rows.
- Tests verify column pruning, `AND` conjunct splitting, `ORDER BY`/`LIMIT`/`OFFSET` pushdown into `OrderedIndex` and PK `RowRange` (including bounded memory and row reads on `WHERE stock <= 10 ORDER BY stock ASC, id ASC LIMIT 25` with `price_cents / 100 AS price_usd`), and correct non-pushdown when `ORDER BY` references a computed expression or `DISTINCT`/`post_filter` is present.

## Outcome

- Added `split_pushable_filter`, `collect_expr_cols`, `collect_order_by_cols`, `build_scan_schema`, `build_pruned_base`, and `try_push_order_limit` in `crates/rizzdb-query/src/sql/expr_eval.rs`.
- Updated `exec_scan_with_exprs` and `exec_agg_from_rows` to split top-level `AND` conjuncts (pushing plain predicates into `base_stmt.filter` while retaining expression predicates in `post_filter`) and to prune `base_stmt.items` to only the distinct referenced table columns instead of `SelectItem::Wildcard`.
- Updated `exec_scan_with_exprs` to push `ORDER BY`, `LIMIT`, and `OFFSET` into `base_stmt` (mapped to unambiguous 1-based base ordinals) whenever `post_filter` is empty, `!select.distinct`, and every sort key resolves unambiguously to an orderable base column (including column aliases, ordinals, unprojected base columns, and joins, while correctly refusing computed expressions or expression aliases that shadow base columns).
- Added `expr_eval_pushes_down_pruning_order_limit_and_plain_conjuncts` in `crates/rizzdb-query/tests/sql.rs` verifying the `WHERE stock <= 10 ORDER BY stock ASC, id ASC LIMIT 25` + `price_cents / 100 AS price_usd` query under a 128 KiB `QueryMemoryPool` (`OrderedIndex idx_products_stock ... keep=first(25)`, `RowsFetched == 25`, wide columns pruned), PK `ORDER BY DESC LIMIT` composition, aliased/ordinal/unprojected `ORDER BY` + `OFFSET`, non-pushdown edge cases (computed alias, shadowed base column name, `DISTINCT`), mixed `AND` conjunct splitting, `exec_agg_from_rows` pruning, and `JOIN` pushdown under the 128 KiB budget.
- Verified with `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`, `scripts/records.py check`, and `cargo nextest run --workspace --profile ci` (1490/1490 passed).

