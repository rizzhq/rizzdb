---
id: MS-0010
title: "Scaling on one node and beyond"
status: planned
created: 2026-12-03
---

# MS-0010 — Scaling on one node and beyond

## Goal

Multi-core OLAP execution (`ISS-0016` morsel parallelism, closing the 2.4–3.9× 4-thread DuckDB gap),
pipelined multi-way joins & spilling (`ISS-0019` closing the 60× 3-way join cliff; `ISS-0105`),
whole-buffer SIMD `LIKE` and zero-copy string-view high-cardinality `GROUP BY` (`ISS-0146`),
single-node partitions (`ISS-0020`), and primary-follower replication (`ISS-0021`).

Exit criteria and a protocol are set with the user before the milestone becomes active.
