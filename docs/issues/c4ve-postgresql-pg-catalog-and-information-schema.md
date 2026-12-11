---
id: ISS-c4ve
title: "PostgreSQL pg_catalog and information_schema introspection for ORMs"
status: planned
priority: P1
milestone: MS-0020
depends: []
created: 2026-12-11
---

# ISS-c4ve — PostgreSQL pg_catalog and information_schema introspection for ORMs

## Goal

Mainstream PostgreSQL ORMs, GUI clients, and migration tools (Prisma, Drizzle, SQLAlchemy, Diesel,
`psql \dt`/`\d`) issue introspection queries against `pg_catalog` (`pg_class`, `pg_namespace`,
`pg_attribute`, `pg_type`, `pg_index`, `pg_constraint`) and `information_schema` (`tables`,
`columns`, `table_constraints`). Expose virtual catalog views over RizzDB's live snapshot metadata
and verify E2E compatibility with real ORM/CLI clients over `rizzdb-server`.
