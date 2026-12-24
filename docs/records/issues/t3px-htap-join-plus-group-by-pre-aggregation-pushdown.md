---
id: IS-t3px
title: "HTAP join plus GROUP BY pre-aggregation pushdown and late PK lookup"
status: planned
priority: P1
milestone: MS-0046
depends: [IS-6tyv]
created: 2026-12-24
---

# IS-t3px — HTAP join plus GROUP BY pre-aggregation pushdown and late PK lookup

## Goal

Eliminate unnecessary full hash joins and wide multi-column hash aggregations on star/HTAP
`fact JOIN dim ON dim.pk = fact.fk GROUP BY dim.pk, dim.cols... ORDER BY agg DESC LIMIT k` queries
by pushing partial aggregation on the join key below the dimension join (or grouping by `dim.pk`
and performing late PK point-lookups for only the surviving / Top-N dimension rows).

## Scope

- Detect general-purpose `INNER JOIN` on a dimension table's primary key where all aggregates
  depend only on the fact side (or decomposable aggregates) and all extra `GROUP BY` columns are
  functionally dependent on `dim.pk`.
- Execute compact pre-aggregation on `fact.fk`, apply `HAVING` / Top-N `ORDER BY ... LIMIT` where
  valid (or join only the aggregated key set), and fetch `dim` payload columns via `Read::Points`
  instead of hashing and streaming the full `dim` table (e.g. 1M rows).
- Ensure `JoinPlan::explain` accurately reports window and pre-aggregation execution plans, and
  preserve exact SQL semantics for `NULL` join keys, empty tables, non-matching FKs (inner join
  filtering), `HAVING`, and ties.
- Verify with PG 19 differential tests, spill tests, and `pgwire` tests.
