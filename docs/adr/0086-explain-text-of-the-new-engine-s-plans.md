# ADR-0086 — EXPLAIN text of the new engine's plans

- **Status:** accepted
- **Created:** 2026-12-16
- **Amended by:** [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md)
- **Related:** [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md), [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md), [ADR-0129](0129-native-jsonb-path-level-planner-statistics-and.md)

## Context

The old engine prints `EXPLAIN` from its physical plan, and tests, the bench suites and users
read that text: the read's line (`OrderedIndex idx … keep=first(5)`), `Filter` for what the read
leaves, and the query stats' one-line `plan`. The new engine (`rizzdb-exec`) chooses a table's
read at execution, from the statement's parameter values, so a text fixed at prepare would not
say what runs. Before the old engine goes, the new one must print its own plans.

## Decision

- `EXPLAIN` prints the new engine's plan as lines, outermost operator first; an operator's
  inputs are indented two spaces under it (`Join`, a derived table, `Union` arms, `SubPlan`).
- The lines above a table are `Limit n`, `Offset n`, `Sort [key dir]`, `Distinct`, then
  `Project [names]` or `HashAggregate group=[…] aggs=[…]`, then `Filter <expr>`.
- A table's read is the one `access::choose` returns for the parameter values given (none for
  plain `EXPLAIN`). It keeps the old engine's names where the read is the same: `RowPointLookup`,
  `RowRangeScan`, `OrderedIndex` (`OrderedIndexIn` for several ranges), `BitmapScan`,
  `JsonBitmapScan`, `FtsIndexScan … top_k= ties=`, `Empty`; a whole-table read, which reads the
  named columns, is `TableColumnsScan`. Key bounds print as the values they encode; a prefix's
  range prints as `[v, v]`.
- `Filter` prints the whole filter whenever the read does not answer it exactly: the new engine
  re-checks every conjunct on such a read, not only those the read leaves.
- Subqueries run once per statement are run for `EXPLAIN` (their values pick the outer read)
  and printed under `SubPlan (once)`; correlated ones under `SubPlan (per row)`.
- `EXPLAIN ANALYZE` runs the statement and prints each plan it ran, `Rows: n` and the profile.
- `SqlQueryStats::plan` is the first read line of the plan; `rows_fetched` is the run's
  `RowsFetched` counter, which every stored-row read counts.

## Alternatives considered

- **Print the plan at prepare.** Cheaper, but the read depends on parameter values and table
  sizes, so the text would often name a read that does not run.
- **A new vocabulary.** Clearer names were possible, but tests, bench suites and users match the
  old lines; same reads keep the same names.

## Consequences

`EXPLAIN` of a statement with uncorrelated subqueries runs them. Plans the old engine has and
the new one lacks no longer print (`IndexExtremes`, `JsonOrderedTopNScan`, column-scan
`pushdown=`); each label is ported or retired with the unified executor.

## Amendments

### 2026-12-16

The new engine gained the reads the old engine had and it lacked, and prints them:

- `MIN`/`MAX` read from key ends print `IndexExtremes <table> [<column> min|max, ..]`.
- A read in order that runs the filter and stops after `n` kept rows prints `stop=first(n)` or
  `stop=last(n)` in place of `keep=`: `RowRangeScan t range=.., stop=first(n)` and
  `OrderedIndex[In] idx range=.., stop=..`. When it reads only the rows of a bitmap scan it adds
  `, prefilter=<bitmap scan>` (` exact` when those rows pass the whole filter); when it reads only
  the rows the JSON-path bitmap indexes keep, `, prefilter=JsonBitmap <indexes> candidates=n`.
  This replaces the old engine's `JsonOrderedTopNScan`.
- A whole-table read prints what the scan answers after its columns: `pushdown=<col in
  [lo, hi) AND col LIKE 'p' ..>` when it tests `LIKE`, `json_filters=[col.path:Type, ..]` for
  JSON-path tests and `json_projs=[col.path:Type, ..]` for JSON-path reads it computes.
- `JsonBitmapScan` names every index whose rows it reads, the bitmap indexes of the
  statement's equalities included (`idx_json ∧ idx_cat`).
- A read of rows no row can pass prints `Empty <table>`, where the old engine printed
  `candidates=0` or `JsonOrderedTopNScan empty`.

An `OR` of keyset bounds reads one side of the key, and prints as that range.

### 2026-12-24 — [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md)

Extends `EXPLAIN ANALYZE` with per-query heap allocation counters (`alloc_bytes`, `alloc_count`, `peak_live_bytes`) via `QueryAllocScope`.
