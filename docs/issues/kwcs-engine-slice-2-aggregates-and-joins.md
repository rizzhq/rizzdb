---
id: ISS-kwcs
title: "Engine slice 2: aggregates and joins"
status: done
priority: P1
milestone: MS-0038
depends: [ISS-d0dh]
created: 2026-12-15
adrs: [ADR-0041, ADR-0079]
closed: 2026-12-15
---

# ISS-kwcs — Engine slice 2: aggregates and joins

## Goal

Aggregate and join operators of the new engine (hash join, lookup join, grouped and ungrouped aggregates) with join ordering from row-count and distinct-value estimates. Gate as slice 1.

## Outcome

Aggregates and joins run on the new engine (`rizzdb-exec`).

- **Aggregates:** the column kernels (`Aggregator`, `Distinct`, the dictionary kernels) moved
  into `rizzdb-exec` and are metered through `Resources`; the old engine calls the same code.
  A grouped or ungrouped aggregate folds there, falling back to the row fold for what the
  kernels do not take (`STRING_AGG`, overflow). `COUNT(*)` that an exact ordered-index range
  or JSON-path bitmap answers counts index entries without reading rows.
- **Joins:** inner and left joins of tables (`NATURAL` included) as a left-deep chain of hash
  joins over each table's single-table plan, so every joined table keeps its access paths; a
  small side reads the keyed side by its keys (lookup join); a sorted `LIMIT` over the first
  table reads it a window at a time. With only inner joins the order is chosen at execution
  from row estimates (ADR-0079 amendment). Semi and anti joins stay on the old engine.

Exit criteria:

- **Differential: MET.** Zero differences: workspace `ci` with the comparison on 1645/1645;
  pre-push 12/12 (3571 statements compared, up from 2429); release differentials 356/356 (11926
  compared, up from 8760).
- **Benchmarks within 10%: MET** for every metric the new engine runs (bench host
  `engine-ab-5`, `c3-standard-4-lssd`): `sql_olap_group_by` +1.7%, `sql_json_agg` -0.3%,
  `sql_json_attr_filter` -15.1%, `oltp/2d` +8.8% (ISS-f7e6 still tracks its spread), the rest
  within 3% or faster. The one flagged metric, `dml/dml_insert_row` +19.4%, is an `INSERT`,
  which the new engine does not run; the same run's old-versus-old calibration moved it
  -15.3%. No suite joins tables, so joins were measured locally on the items dataset (six
  queries, 6 rounds): within -7% to +7%, the keyed lookup join -53%.

Not done: semi and anti joins and joins over derived tables (ISS-rsr8); `EXPLAIN` of a join on
the new engine (ISS-zsh6).

