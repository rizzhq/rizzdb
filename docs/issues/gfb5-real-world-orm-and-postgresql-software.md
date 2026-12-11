---
id: ISS-gfb5
title: "Real-world ORM and PostgreSQL software compatibility verification suite"
status: planned
priority: P1
milestone: MS-0020
depends: [ISS-2wpb, ISS-47m6, ISS-r6mz, ISS-c4ve, ISS-ts8q, ISS-fwmy]
created: 2026-12-11
---

# ISS-gfb5 — Real-world ORM and PostgreSQL software compatibility verification suite

## Goal

Unit tests and synthetic SQL queries are not enough to prove drop-in PostgreSQL compatibility for
real applications. Clone/install real upstream PostgreSQL ORMs and PostgreSQL-backed software and
run real-world test suites directly against live `rizzdb-server`:

- Verify mainstream ORMs (e.g., Drizzle, Prisma, SQLAlchemy, Diesel, `sqlx`) covering schema
  introspection, migrations, CRUD, `FOREIGN KEY` relations, `ON CONFLICT` upserts, `RETURNING`,
  nested `SAVEPOINT` transactions, and connection pooling;
- Identify and run compatible subsets of real upstream ORM / PostgreSQL client / open-source PG
  application test suites against `rizzdb-server`, logging or fixing concrete dialect/protocol gaps
  discovered in practice;
- Package a repeatable verification harness under `scripts/` (and CI/nightly coverage where feasible)
  reporting exact pass/skip/fail compatibility status per ORM/client.
