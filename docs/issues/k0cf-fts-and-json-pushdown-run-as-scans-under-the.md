---
id: ISS-k0cf
title: "FTS and JSON pushdown run as scans under the typed operators instead of their own row loops"
status: done
priority: P1
milestone: MS-0032
depends: [ISS-gkw3]
split-from: ISS-gkw3
created: 2026-12-14
adrs: [ADR-0071]
closed: 2026-12-14
---

# ISS-k0cf — FTS and JSON pushdown run as scans under the typed operators instead of their own row loops

## Goal

Full-text (`fts_pushdown.rs`, `MATCH ... AGAINST`, `bm25()`) and JSON-path pushdown
(`json_pushdown.rs`, `expr_eval/scan.rs::exec_scan_with_json_pushdown`,
`agg.rs::exec_agg_with_json_pushdown`) each run their own row loop, evaluating `SqlExpr` through
`eval_sql_expr_with` with resolver hooks (`resolve_fts`, `resolve_json`) that intercept
subexpressions. They are a third and fourth copy of filter/project/aggregate.

When this issue closes, an FTS or JSON-bitmap pushdown is a scan that yields batches with its
computed columns (score, extracted path values) as extra slots of the bound plan, and the typed
operators of ISS-gkw3 / ISS-d931 do the filtering, projection, aggregation and ordering above it;
the per-path row loops and the resolver hooks are deleted.

## Outcome

Done. Full-text and JSON pushdowns are scans under the typed operators (ADR-0071):
- **Pushdown as a lazy virtual table.** `VirtualReader` gains lazy tables, `LazySource`:
  their rows come from a scan over the wrapped reader, in batches, read on demand. A pushdown
  registers one under the base table's name. Its columns are the table's own, with the same
  ids, plus one computed column per pushed call:
  - a `Bool` per `fts_match` / `MATCH ... AGAINST` spec;
  - a `Float64` per `bm25()` spec;
  - the extracted value per JSON path projection.
- **Rewritten statement** (`sql/pushdown.rs`). The statement is rewritten to read the computed
  columns, a `NULL` FTS query becomes `false` / `0.0`, wildcards list the live columns, and
  `WHERE` keeps what the pushdown did not apply. It then runs through `exec_select_typed`:
  vector scan, `vec_agg`, sort / distinct / paging. Top-K (Block-Max WAND) and ordered top-N
  pages come out of the index walk already past `OFFSET`, and the outer statement orders them
  again.
- **Sources.** `FtsScan` reads matched ids in chunks of 4,096, the WAND page, or the whole
  table, and appends match flags and scores per batch. `JsonScan` reuses
  `JsonSubcolPlan::open_batches` (shredded subcolumns, `JsonBitmap` candidates) and a new
  `top_n_batch` for the ordered walk. Both read only the columns the rewritten statement
  names.
- **Deleted.** The FTS executor's top-K and general row loops, its aggregate loop
  (`exec_fts_agg_from_batches`) and `eval_fts_override`. The JSON scan and aggregate row loops
  (`exec_scan_with_json_pushdown`, `exec_agg_with_json_pushdown`). The planners'
  output-schema computation (`needed_meta` / `needed_quals`, the FTS `needed_cols` walk).
  `match_json_proj_col`. The old aggregate meta helpers that only those loops used. The unused
  `HashMapAllocExt` / `try_push_budgeted` budget helpers.
- **Lines:** −1,960 / +610 in production code.

Verification:
- `cargo nextest run --workspace --profile ci`: 1,584 passed. `--pre-push` and `--differentials` pass.
- The FTS budget test now uses distinct payloads. The streamed FTS scan no longer holds every
  candidate batch, so identical (dictionary-encoded) strings fit in the pool's free allowance.

FTS / JSON bench (200,000 documents with a full-text and a JSON-bitmap index, median ms, ISS-d931 → this):

| Query | Before | After |
|---|---:|---:|
| `COUNT(*) WHERE fts_match` | 1.22 | 1.22 |
| rows `WHERE fts_match` | 1.62 | 1.33 |
| `fts_match(...) OR cat = 3` | 79.4 | 18.6 |
| grouped `AVG(bm25())` | 1.89 | 1.91 |
| JSON bitmap `COUNT(*)` | 0.18 | 0.06 |
| JSON bitmap rows | 2.78 | 1.93 |
| JSON `LIMIT 10` / ordered top-N | 0.067 / 0.194 | 0.061 / 0.180 |
| JSON grouped over bitmap | 8.2–10.7 | 8.5–10.8 |

The results are the same, except that the order of `GROUP BY` rows differs where the
statement has no `ORDER BY`.

- **Bare calls read as columns.** An output item or order key that is a pushed call alone
  becomes a plain column of the scan, under the call's output name. The rewritten top-K
  statement then takes the plain planner path, not the expression path. That brought
  `fts-probe` `sql_fts_topk_bm25` from 0.060 ms back to 0.037 ms; before this issue it was
  0.027 ms. The other `fts-probe` queries are unchanged (2 alternating runs).
- **What is left of the gap.** 262k → 322k callgrind instructions per query, which is binding,
  optimizing and planning the rewritten statement over the virtual table. It is the typed
  path's per-statement cost, which ISS-sq0b (MS-0032) reduces for every short statement before
  the performance gate.

Found and filed:
- ISS-07x4: `GROUP BY 1` is rejected, already at 046e439.
- ISS-sq0b: short statements plan once.
