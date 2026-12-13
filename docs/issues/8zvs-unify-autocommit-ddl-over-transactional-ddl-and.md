---
id: ISS-8zvs
title: "Unify autocommit DDL over transactional DDL and extract shared CommitFence for bulk_load and COPY"
status: planned
priority: P1
milestone: MS-0029
depends: []
created: 2026-12-13
---

# ISS-8zvs — Unify autocommit DDL over transactional DDL and extract shared CommitFence for bulk_load and COPY

## Goal

During `MS-0028`, parallel DDL and write paths repeatedly drifted out of sync: `ddl.rs` (7
commits) vs. `txn/ddl.rs` (9 commits) diverged on pre-images, unique fences, skip-index deltas,
and post-close gating, while `bulk_load.rs` (7 commits) and `server/copy.rs` (9 commits) each
had to independently wire `CommitOutcomeUnknown`, `CloseState`, unique/FK/`CHECK` validation,
and sidecar updates.

Consolidate DDL and write-commit invariants behind single shared paths:

- Collapse autocommit engine DDL (`crates/rizzdb-txn/src/ddl.rs`) into a thin wrapper over the
  staged transactional DDL path (`crates/rizzdb-txn/src/txn/ddl.rs`, `ADR-0060`; inspired by
  `refs/duckdb/src/catalog/catalog_set.cpp`) so one DDL engine serves both autocommit and
  `BEGIN ... COMMIT/ROLLBACK`.
- Extract a shared `CommitFence` / manifest-install barrier used by both `Txn::commit` and
  `bulk_load` so `CloseState` gating, `CommitOutcomeUnknown` on ambiguous durable sync
  (`ADR-0003`, `ADR-0051`), and sidecar invalidation/updates cannot be bypassed.
- Route `COPY FROM STDIN` constraint and index checks through the same validation contract as
  `INSERT` (`refs/postgres/src/backend/commands/copyfrom.c`) without regressing `COPY`
  throughput, and record the unified boundary in an ADR.
