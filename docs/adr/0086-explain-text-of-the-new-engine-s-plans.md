---
id: ADR-0086
title: "EXPLAIN text of the new engine's plans"
status: accepted
created: 2026-12-16
issues: [ISS-k3cj]
---

# ADR-0086 — EXPLAIN text of the new engine's plans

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
`pushdown=`); ISS-1rk4 ports or decides each.
