---
id: MS-0013
title: "Complete e-shop with administration and cross-DB benchmark"
status: planned
created: 2026-12-06
---

# MS-0013 — Complete e-shop with administration and cross-DB benchmark

## Goal

A complete e-shop application — storefront plus administration — covering users and roles,
the full order lifecycle (cart, concurrent inventory reservation, checkout, fulfillment,
cancellation/returns), warehouse stock, logistics, product reviews, and real-time admin
analytics, backed by RizzDB and benchmarked head-to-head against alternative databases
(PostgreSQL, SQLite) on the same domain scenarios.

- **Full OLTP + HTAP workflows:** Multi-table transactions, contention on hot inventory rows,
  secondary indexes under sustained writes, review and sales aggregations, and live admin
  dashboards reading from the same database with zero ETL.
- **Cross-DB comparison:** Shared SQL/client layer (over pgwire from MS-0007) and
  reproducible load harness running the identical storefront + admin workload against RizzDB
  and reference databases, instrumented with the OTel backend from MS-0012.

Exit criteria and a protocol are set with the user before the milestone becomes active.
