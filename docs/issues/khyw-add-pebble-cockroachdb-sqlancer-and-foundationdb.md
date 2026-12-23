---
id: ISS-khyw
title: "Add Pebble, CockroachDB, SQLancer, and FoundationDB to reference repositories"
status: done
priority: P2
depends: []
created: 2026-12-23
closed: 2026-12-23
---

# ISS-khyw — Add Pebble, CockroachDB, SQLancer, and FoundationDB to reference repositories

## Goal

`docs/references.md` and `scripts/fetch-refs.py` lacked four high-value reference codebases for
metamorphic LSM testing, read-your-writes transaction overlays, memory-safe PostgreSQL wire/SQL
semantics, and automated SQL logic-bug oracles (`pebble`, `cockroach`, `sqlancer`, and
`foundationdb`).

When this closes:
1. `scripts/fetch-refs.py` fetches `pebble` and `sqlancer` (shallow) plus `cockroach` and
   `foundationdb` (sparse checkouts keeping total footprint small).
2. `docs/references.md` documents verified file-level study pointers for all four repositories.

## Outcome

- Added `pebble`, `cockroach` (sparse: `pkg/sql/pgwire`, `pkg/sql/opt`, `pkg/sql/catalog`,
  `pkg/sql/sem`, `pkg/sql/querycache`, `pkg/internal/sqlsmith`), `sqlancer`, and `foundationdb`
  (sparse: `fdbclient`, `flow`, `design`) to `scripts/fetch-refs.py` and `docs/references.md`
  with verified topic-table pointers.
- Cloned all four repositories into `refs/` (`pebble` 31M, `cockroach` 77M, `sqlancer` 14M,
  `foundationdb` 13M; 135M total) and verified `scripts/check-scripts.py` and `scripts/records.py check`.

