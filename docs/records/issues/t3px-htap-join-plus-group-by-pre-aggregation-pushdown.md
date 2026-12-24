---
id: IS-t3px
title: "HTAP join plus GROUP BY pre-aggregation pushdown and late PK lookup"
status: done
priority: P1
milestone: MS-0046
depends: [IS-6tyv]
created: 2026-12-24
closed: 2026-12-24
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

## Outcome

- Added general-purpose [`PreAggJoin`](crates/rizzdb-exec/src/pre_agg_join.rs) for 2-table
  `INNER JOIN` queries on a single-column dimension primary key (`dim.pk = fact.fk`) where
  `GROUP BY` includes `dim.pk`/`fact.fk`, all other `GROUP BY` expressions depend only on `dim`,
  and all aggregates depend only on `fact`.
- Stage 1 runs compact single-key pre-aggregation over `fact.fk` (reusing vectorized kernels and
  spilling). Stage 2 performs late `Storage::pk_points` lookups into `dim`, with an early-stopping
  Top-N path (`select_nth_unstable_by` + `cmp_slots_order` when in-memory, falling back to
  `RunSorter` under tight `query_memory_limit`) and a streaming non-Top-N path when
  `fact_rows <= dim_rows`.
- Added a sparse-span guard in [`Kernel::fold`](crates/rizzdb-exec/src/kernels.rs) so sparse
  integer `GROUP BY` keys hand off to `SparseIntTable` instead of allocating oversized multi-MiB
  dense lane arrays.
- Updated [`JoinPlan::explain`](crates/rizzdb-exec/src/join.rs) to report active `window=N`
  bounded PK-lookup joins and inner ordered scans accurately.
- Verified with `pre_agg_join_late_pk_lookup_parity_spill_and_window_explain`
  (`crates/rizzdb-query/tests/fast/sql/joins.rs`), `pgwire_htap_pre_agg_join_late_pk_lookup`
  (`crates/rizzdb-server/tests/suite/pgwire_basic.rs`), `scripts/check-closeout.py --pre-push`
  (20/20 passed), and local 10k release `catalog` benchmark (`htap_join_group_topn` warm p50
  `6.97 ms` -> `0.40 ms`, 17× faster, 16 `pk_points` reads, exact SHA-256 parity `b63e7feb`).

