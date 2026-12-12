---
id: ISS-1h6c
title: "Publish Astra's independent assessment of transaction semantics, recovery and release evidence"
status: done
priority: P1
depends: []
created: 2026-12-12
closed: 2026-12-12
---

# ISS-1h6c — Publish Astra's independent assessment of transaction semantics, recovery and release evidence

## Goal

Assess whether the hosted database is ready for an application pilot after MS-0026.
Verify PostgreSQL semantics, visibility across access paths and recovery from independent
client observations. Publish a reproducible assessment with evidence, limits and a prioritized
decision for the next milestone. Leave implementation and milestone status unchanged.

## Tests

- Ran the live PostgreSQL 16.2 suite with 600 predicates and seed 20261212.
- Compared transactions and stored numbers through psycopg, checked overlapping FK
  schedules and verified catalog state after a process kill and a backup restore.
- Ran fast closeout and the three targeted long recovery and backup tests.

## Outcome

Published the [assessment](../reviews/2026-12-12-astra.md), executable probe and results.
The expanded project suite passed 1,981 checks and local fast closeout passed 1,452 tests.
Two independent probe runs reproduced the same differences. Filed ISS-f3ny and ISS-rqyp
as P0. The report distinguishes documented DDL and arithmetic behavior from these defects
and identifies the reference major actually run for MS-0026. No engine or milestone changes.
