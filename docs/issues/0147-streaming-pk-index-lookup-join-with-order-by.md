---
id: ISS-0147
title: "Streaming PK/index lookup join with ORDER BY LIMIT pushdown"
status: done
priority: P0
milestone: MS-0017
depends: []
created: 2026-12-07
closed: 2026-12-07
---

# ISS-0147 — Streaming PK/index lookup join with ORDER BY LIMIT pushdown

## Goal

On the 1M-row RizzShop demo, standard multi-table pagination queries such as
`SELECT m.*, p.sku, p.name, w.code FROM inventory_movements m JOIN products p ON p.id = m.product_id JOIN warehouses w ON w.id = m.warehouse_id ORDER BY m.id DESC LIMIT 30`
and the analogous `reviews JOIN products JOIN users ORDER BY r.id DESC LIMIT 40` exceed the
128 MiB query memory budget because the SQL engine plans them as a hash join that materializes
the 1M-row `products` table before sorting and applying `LIMIT`.

Fix this in the query engine itself (no query workarounds in the demo): when a `JOIN` (single
or chained) joins into one or more tables on their `PRIMARY KEY` (an equi-join `right.pk =
left.expr`) and the query has a `LIMIT` (with optional `OFFSET`) or an `ORDER BY` satisfiable
by the driving table's PK / ordered index, execute it as a streaming **PK lookup join** that
reads rows from the driving table in order (or bounded Top-N), resolves each joined table via
O(1) PK point lookups, and stops as soon as `OFFSET + LIMIT` joined rows are emitted — using
`O(LIMIT)` memory and milliseconds of latency even against million-row parent tables.

## Outcome

- Added `crates/rizzdb-query/src/join/lookup.rs` (`try_eval_limit_pk_lookup_join`) and wired it
  into `LogicalPlan::Limit` in `crates/rizzdb-query/src/join.rs` for both `Limit(Sort(...))`
  and `Limit(...)` pipelines.
- Supports single and multi-way chained `INNER` and `LEFT` equijoins against single-column
  primary-key tables (including flipped `INNER` joins where the PK table sits on the left and
  `ORDER BY` targets the right driving table), full cross-chain projection pruning, driving-table
  `WHERE` filters, `ORDER BY` on driving-table columns, and `LIMIT` + `OFFSET`.
- Pulls a bounded window from the driving table using existing single-table `TopKOp` /
  `OrderedIndex` pushdown and resolves each parent table via batched
  `Reader::get_many_by_pk_projected`, automatically widening the window when an `INNER JOIN`
  drops orphan/NULL keys and falling back to the general hash join above `TOP_K_MAX_LIMIT`.
- Verified with `limit_pk_lookup_join_handles_chained_joins_order_by_offset_and_tight_budget`
  in `crates/rizzdb-query/tests/sql.rs` (proving 3-way `INNER` + `LEFT` + flipped + filtered
  joins with `ORDER BY ... DESC LIMIT 15 OFFSET 5` succeed inside a 512 KiB memory pool against
  a ~2.5 MiB parent table) and full `rizzdb-query` CI suite (155/155 passed).
