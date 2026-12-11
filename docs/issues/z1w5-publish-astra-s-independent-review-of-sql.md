---
id: ISS-z1w5
title: "Publish Astra's independent review of SQL integrity, recovery and adoption readiness"
status: done
priority: P1
depends: []
created: 2026-12-11
closed: 2026-12-11
---

# ISS-z1w5 — Publish Astra's independent review of SQL integrity, recovery and adoption readiness

## Goal

Review the current mainline independently from previous assessments. Test the public SQL
interface across both storage layouts, including interactions between constraints, concurrent
commits, schema evolution, backup and recovery. Publish reproducible evidence, product trade-offs
and prioritized follow-ups without changing engine behavior.

## Outcome

Published the [independent review](../reviews/2026-12-11-astra.md) with runnable SQL and a
two-session foreign-key matrix. Tested row and column storage on a local development server at
`71f47fb2`, with PostgreSQL 16.2 controls. All 12 process-kill recovery and 12 backup checks
preserved the expected committed state. Local fast closeout passed 1,424 tests with 91 skipped.
No performance rerun or full nightly matrix.

Filed ISS-6y3w, ISS-7yc5, ISS-epex, ISS-xymt, ISS-yebh and ISS-taen as P0. The review
does not change engine behavior or declare the defects fixed.
