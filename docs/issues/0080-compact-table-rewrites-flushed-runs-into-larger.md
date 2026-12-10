---
id: ISS-0080
title: "compact_table_rewrites_flushed_runs_into_larger_row_groups fails under tiny LSM settings"
status: planned
priority: P1
milestone: MS-0009
depends: []
created: 2026-12-04
---

# ISS-0080 — compact_table_rewrites_flushed_runs_into_larger_row_groups fails under tiny LSM settings

## Goal

- `RIZZDB_LSM_TINY=1 cargo nextest run --workspace` fails one test,
  `rizzdb::facade_and_server compact_table_rewrites_flushed_runs_into_larger_row_groups`:
  "Column: chunks read 2000 before, 525 after", where the test asks for at most a quarter
  (500). Seen on 2026-12-04 on `main` at 31d88ec (before ISS-0068's change, and the same
  after it); the test passes with the default settings.
- When closed: the test holds under tiny settings (its bound follows the settings' group
  sizes, or the compaction's output does), and the nightly `lsm-tiny` job is green.
