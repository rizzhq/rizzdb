---
id: ISS-0138
title: "Pgwire IN-list lookup and statement-cache overhead reduction"
status: planned
priority: P2
milestone: MS-0014
depends: []
created: 2026-12-07
---

# ISS-0138 — Pgwire IN-list lookup and statement-cache overhead reduction

## Goal

- In Probe B ([perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md)), `SELECT id, title,
  price_cents FROM products WHERE id IN (<50 literal ids>)` over pgwire takes `2.14–2.19 ms` on
  RizzDB vs `0.68 ms` on PostgreSQL 16 (3.1× slower) and `1.24 ms` on MySQL 8.4 (1.7× slower),
  despite RizzDB beating both engines on single-key point reads (`0.36` vs `0.46–0.48 ms`).
- Profile the parse/bind/batch-lookup/pgwire-encode breakdown for 10–100 key `IN` lists (complementing
  `ISS-0108` for huge lists) and close the gap toward PostgreSQL (`<1.0 ms` p50).
