---
id: ISS-47m6
title: "FOREIGN KEY constraints and referential integrity"
status: planned
priority: P1
milestone: MS-0020
depends: []
created: 2026-12-11
---

# ISS-47m6 — FOREIGN KEY constraints and referential integrity

## Goal

Cloud applications and ORMs expect relational referential integrity enforced by the database.
RizzDB currently rejects `REFERENCES` / `FOREIGN KEY` DDL. Add persisted foreign-key definitions
in the catalog, transactional enforcement on `INSERT`/`UPDATE`/`DELETE` under MVCC snapshot
isolation (supporting `RESTRICT`/`NO ACTION`, `CASCADE`, and `SET NULL`), and differential tests
against PostgreSQL/SQLite.
