---
id: ISS-rsr8
title: "Engine slice 3: subqueries, set operations and CTEs"
status: done
priority: P1
milestone: MS-0038
depends: [ISS-kwcs]
created: 2026-12-15
adrs: [ADR-0079]
closed: 2026-12-15
---

# ISS-rsr8 — Engine slice 3: subqueries, set operations and CTEs

## Goal

Subqueries as dependent joins removed by decorrelation, set operations and CTEs as plan nodes of the new engine; no separate subquery executor remains. Gate as slice 1.

## Outcome

Subqueries, set operations, `WITH` items and table functions run on the new engine
(`rizzdb-exec`, ADR-0079 amendment).

- **Sources:** a `WITH` reference is the derived table of its item; derived tables, `UNION`
  arms and table functions (`generate_series`, `pg_partition_ancestors`) are plan sources,
  joined like tables; semi and anti joins run as hash and lookup joins.
- **Subqueries that read no outer row** run once per execution and their values are
  substituted into the plan.
- **Correlated subqueries:** a `[NOT] EXISTS` or `IN` `WHERE` conjunct becomes a semi- or
  anti-join (`decorrelate`); every other one is applied once per distinct outer value with
  the outer columns as parameters, in the select list, `WHERE`, `ORDER BY`, and over an
  aggregation's rows (`HAVING` included).

Exit criteria:

- **Differential: MET.** Zero differences: workspace `ci` with the comparison on 1650/1650;
  pre-push 12/12 (4051 statements compared, up from 3571); release differentials 356/356
  (14698 compared, up from 11926). Statements the new engine does not cover in the workspace
  run fell from 344 to 154.
- **Benchmarks within 10%: MET** for every metric the new engine runs (bench host
  `engine-ab-6`, `c3-standard-4-lssd`), except `oltp/2d` +13.5%, the gap ISS-f7e6 owns
  (+8.8% to +16% across `engine-ab-1..5`). The other flagged metric, `fts/fts_update_docs`
  +41.2%, is an `UPDATE` the new engine does not run, also in ISS-f7e6. The same run's
  old-versus-old half moved metrics by up to 20.5%. No suite runs a subquery or set operation.
- **No separate subquery executor: NOT MET.** Correlated subqueries under `CASE`/`AND`/`OR`,
  aggregates of outer columns in a subquery, correlated subqueries in an aggregate's argument
  and correlated `IN` outside `WHERE` still run on the old engine: ISS-91rr (before ISS-zsh6).
