---
id: ISS-0013
title: "GCE standing comparison table (PG, SQLite, DuckDB)"
status: in-progress
priority: P1
milestone: MS-0007
depends: [ISS-0010]
---

# ISS-0013 — GCE standing comparison table (PG, SQLite, DuckDB)

## Goal

- Full GCE standing comparison table ([comparison-table.md](../experiments/comparison-table.md))
  driver for PostgreSQL (4-thread OLTP), SQLite (1 M rows) and DuckDB (10 M analytics), and the
  first dated GCE host column.
- From the suggestion box (2026-11-28): the protocol's "current DuckDB release" is "the
  newest release that publishes `duckdb_cli-linux-amd64.zip`" (2.0.x tags publish none; v1.5.6
  is pinned), found without the GitHub API (closed to the sandbox); the results documents keep
  a per-command wall-time table, so a suite's planned time can be computed from the repository.
