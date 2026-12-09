---
id: MS-0009
title: "Verification gaps closed"
status: planned
created: 2026-12-03
---

# MS-0009 — Verification gaps closed

## Goal

Build a production-grade verification architecture and CI pipeline immediately after `MS-0019`,
closing every blind spot that allowed Stratum-B defects to reach `main` while keeping local
developer feedback fast:

- Overhaul test tier placement (retire the 120-line hardcoded exclusion list in
  `.config/nextest.toml` via structural `tests/fast`/`tests/suite`/`tests/diff`/`tests/slow`
  organization) and eliminate wall-clock and `lsm-tiny` flakes (`ISS-0072`, `ISS-0080`) so
  `nightly.yml` is reliably 100% green.
- Extend `tests/model`, `loom`, and multi-writer `SimVfs` crash loops to cover `BulkLoad`,
  `FtsIndex`, `JsonBitmap`, `JsonShredded`, and DDL (`CREATE`/`DROP`/`ALTER TABLE`), plus
  `SimVfs` read/open fault injection, `wal-spare` rename fix, sim-clock `stall_timeout`, and
  `locks::assert_held` (`ISS-0017`).
- Add a randomized SQL differential oracle against SQLite with `ALTER TABLE`, `JSON`, `FTS`,
  `Decimal`, CTEs, subqueries, and a strict "never panics" invariant (`ISS-a1d5`).
- Add decoder & wire-protocol fuzzing (SQL, `pgwire`, `rizzdb-http`, `.run`, `.fts`, `.jbm`, WAL,
  manifest) with deterministic CI corpus replay, schedule `crash-campaign.yml`, add `pg-drivers`
  and macOS socket smoke checks to CI, enforce a green `nightly.yml` gate on milestone close, and
  fix benchmark integrity gaps (`ISS-mgj2`).
- Complete remaining storage format/memory caps, backpressure/durability polish, and SQL
  `CHECKPOINT`/`COMPACT` testing statements (`ISS-0043`, `ISS-0051`, `ISS-5we3`).

Exit criteria and a protocol are finalized with the user before the milestone becomes active.
