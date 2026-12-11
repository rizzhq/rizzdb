---
id: MS-0020
title: "PostgreSQL SQL and ORM compatibility"
status: planned
created: 2026-12-11
---

# MS-0020 — PostgreSQL SQL and ORM compatibility

## Goal

Close the SQL, wire-protocol, and catalog gaps blocking real cloud applications and PostgreSQL ORMs
(Prisma, Drizzle, SQLAlchemy, Diesel, `sqlx`) from adopting `rizzdb-server` as a drop-in
single-node PostgreSQL replacement ([positioning](../positioning.md),
[2026-12-11-claude.md](../reviews/2026-12-11-claude.md)):

- `FOREIGN KEY` constraints and referential actions (`ISS-47m6`);
- `INSERT ... ON CONFLICT` (UPSERT) and `RETURNING` clauses on DML (`ISS-r6mz`);
- Ordinary SQL breadth: `INSERT ... SELECT`, column `DEFAULT`/`CHECK`, `DECIMAL` arithmetic,
  implicit numeric coercion, `||`/`%`, scalar/date functions (`ISS-ts8q`);
- `pg_catalog` and `information_schema` introspection for ORMs and migration tools (`ISS-c4ve`);
- `COPY FROM STDIN` bulk ingest over pgwire (`ISS-e62k`);
- Streaming pgwire result sets and connection-pooler compatibility (`DISCARD ALL`, `DEALLOCATE`,
  `SET`) (`ISS-2wpb`);
- `VIEW` definitions, set operations (`UNION` / `INTERSECT` / `EXCEPT`), and `WITH RECURSIVE`
  (`ISS-hxbe`);
- SQL window functions (`OVER`, `PARTITION BY`, `ORDER BY`, frames) (`ISS-tqcm`).

Exit criteria and a protocol are set with the user before the milestone becomes active.
