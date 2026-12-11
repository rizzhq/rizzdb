---
id: ISS-0077
title: "The index coverage wait parks instead of spinning"
status: planned
priority: P2
milestone: MS-0024
depends: []
created: 2026-12-04
---

# ISS-0077 — The index coverage wait parks instead of spinning

## Goal

With a background executor, `wait_until_covered` (`rizzdb-txn/src/maintenance.rs`) spins with
`yield_now` for its whole timeout while an index catches up: one core busy for the wait. A
parked wait, woken when coverage advances, costs nothing while waiting.

When the issue closes, the wait parks and is woken by the coverage change (with the timeout
kept), and a test shows it returns as soon as coverage is reached.

From the suggestion box (2026-11-29).
