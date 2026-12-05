---
id: ISS-0108
title: "A statement with a very long list of values spends its time before the scan"
status: planned
priority: P3
milestone: MS-0008
depends: []
split-from: ISS-0096
created: 2026-12-05
---

# ISS-0108 — A statement with a very long list of values spends its time before the scan

## Goal

- `SELECT COUNT(*) FROM facts WHERE id IN (<200 000 values>)` over 1M rows of a
  column-primary table takes 354 ms (the session, 2026-12-05, after ISS-0096), where the same
  statement with 20 000 values takes 40 ms and the scan with a membership test is about
  25 ms whatever the list's length: about 1.6 µs a value goes before the scan (parsing the
  list, one expression per value and their tree in the parser and the binder, the merge into
  the list). Not profiled. SQLite takes 370 ms for the statement, DuckDB with one thread
  2260 ms.
- The class: statements that carry a list of tens of thousands of values or more (ids from
  another system).
- When closed: the cost before the scan is profiled, and the parser builds a list of
  literals as one node (no expression per value) if that is where the time goes; the figure
  above is measured again.
