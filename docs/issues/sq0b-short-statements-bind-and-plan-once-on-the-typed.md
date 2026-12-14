---
id: ISS-sq0b
title: "Short statements bind and plan once on the typed path"
status: done
priority: P1
milestone: MS-0032
depends: []
created: 2026-12-14
adrs: [ADR-0072]
closed: 2026-12-14
---

# ISS-sq0b — Short statements bind and plan once on the typed path

## Goal

Short statements on the typed path pay for binding and planning several times per statement,
and the cost stacked up over MS-0032. Measured against the baseline `046e439` (or the commit
before the issue that added it):
- ISS-gkw3: short `UNION`, CTE `UNION`, scalar-subquery and `SELECT ... WHERE id < 50`
  statements (`rizzdb-sqlbench`, 50k rows) are 5–25% slower.
- ISS-d931: `j_limit_order` costs +4.5% instructions.
- ISS-k0cf: `fts-probe` `sql_fts_topk_bm25` goes from 0.027 to 0.037 ms (callgrind: 262k →
  322k instructions per query). The rewritten statement is bound, optimized and planned over
  the pushdown's virtual table, after the FTS planner has already planned it.

Where the time goes:
- `exec_select_with_exprs` builds the scan schema and a pruned base statement.
- `compile_vec_scan` prepares a `PlainPlan`: bind, optimize, `plan_logical`.
- `compile_order_keys` binds the whole statement again.
- Every expression item is bound again in `compile_expr`.
- `LogicalPlan` and `TableDef` clones are built and dropped per statement.

When this issue closes:
- A statement is bound once, and its scan, filter, projection and order keys compile from that
  one bound plan.
- The figures above are back within the milestone's 10% same-host noise of `046e439`.

This is the work criterion 5 of MS-0032 depends on.

## Outcome

Instructions per statement (callgrind: (21 runs − 1 run) / 20), same host. The percentages
compare with `046e439` measured in the same run as the final build:

| Statement | `046e439` | Before | After |
|---|---:|---:|---:|
| `pk_lt_50` | 209,421 | 228,404 | 203,337 (−2.8%) |
| `lit_scalar` | 247,162 | 266,188 | 227,778 (−7.6%) |
| `pk_lt_100_null` | 653,370 | 604,190 | 564,362 (−13.7%) |
| `scalar_subq` | 9,404,817 | 10,306,117 | 9,518,587 (+0.6%) |
| `union_distinct_cat` | 14,666,569 | 15,288,938 | 14,641,298 (−0.2%) |
| `cte_union` | 3,904,387 | 4,114,307 | 3,913,714 (+0.2%) |
| `agg_small` | 142,049 | 183,522 | 143,764 (−3.4%) |
| `max_cat2` | 9,234,653 | 10,094,957 | 9,353,999 (+0.9%) |
| `sql_pk_point` | 453,301 | 460,842 | 454,375 (+0.4%) |
| `j_limit_order` (vs ISS-gkw3) | 366,813 | 389,016 | 341,415 (−6.9%) |
| FTS top-k BM25 (vs ISS-d931) | 260,139 | 320,242 | 260,964 (+0.3%) |

Three causes, three fixes:
- **Streaming cursor sort (ISS-4gts):** `RowCursor` sorted 24-byte `(RowId, Option<Row>)`
  entries; an ordered-index range (`max_cat2`, `scalar_subq`) paid 8% for it. The cursor now
  takes the row ids and the own images apart and sorts the plain ids, skipping the sort when
  they are already in order.
- **Table definition copies:** six to seven `TableDef` copies per statement (~15k
  instructions), present at `046e439` too. The catalog shares definitions as `Arc<TableDef>`
  through `Txn`, `Reader`, `CatalogLookup`, plans and bound statements (ADR-0072).
- **FTS top-k re-plan (ISS-k0cf):** the top-K page is the statement's result in its order, yet
  the rewritten statement was bound, optimized, planned and sorted again. The scan now yields
  the page in rank order, the redundant match filter is dropped, and a statement left with
  plain columns projects the page directly (`pushdown::project_final`).

Not done here: a statement is still bound twice (`SqlBinder` and the logical `binder.rs`),
and order keys and expression items bind again. The figures are back without it, so the
structural part moves to ISS-h7w8 (P1, MS-0032).

Wall clock: plan7/plan8 suites, 6 alternating rounds on this host. Most short statements are
5–20% faster than `046e439`. `max_cat2` showed a +12% median in one 8-round run, with spread
0.9–2.1 ms. Instructions, D1/LL cache misses, `pread` calls and page faults all match
`046e439` within 1–3%, so callgrind (+0.9%) is the tie-breaker. The milestone gate measures
it again on the same-host A/B.

Results: all pushdown statements return the same rows as before (`fj` plan; `f_group` differs
in row order only, with no `ORDER BY`). Full workspace nextest 1,585/1,585.
