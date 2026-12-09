---
id: ISS-5we3
title: "SQL CHECKPOINT and COMPACT statements for memtable-versus-run testing and administration"
status: planned
priority: P2
milestone: MS-0009
depends: []
created: 2026-12-09
---

# ISS-5we3 — SQL CHECKPOINT and COMPACT statements for memtable-versus-run testing and administration

## Goal

Triaged from `docs/suggestions.md` (`ISS-w2e6`, 2026-12-09): SQL currently has no statement to
force a flush/checkpoint or table compaction (`CHECKPOINT` is not parsed), so checking
memtable-versus-run parity through `psql` or `.slt` files requires writing a Rust harness over
`Database::checkpoint` / `Database::compact_table`.

Add SQL `CHECKPOINT` and `COMPACT TABLE <name>` (or `VACUUM` / `COMPACT` syntax — document the
exact grammar in `## Behavior` and an ADR amendment if public SQL surface changes) over embedded
SQL and `pgwire`, with explicit server-side permission/configuration gating where appropriate so
unprivileged wire clients cannot trigger unbounded compaction DoS.

When this closes: `.slt` tests and `psql` sessions can deterministically flush memtables and
compact tables to assert identical query results before and after physical storage transitions.
