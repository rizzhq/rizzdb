---
id: ISS-0126
title: "The comparison measures group commit: several writers at once"
status: in-progress
priority: P3
milestone: MS-0008
depends: []
split-from: ISS-0124
created: 2026-12-06
---

# ISS-0126 — The comparison measures group commit: several writers at once

## Goal

- The comparison's write class (ISS-0095, measured on real disks in ISS-0124) commits from
  one connection, and its mixed class has one writer at a fixed rate. It does not show what
  several writers committing at once get: RizzDB's log groups their commits into one sync,
  SQLite has one writer, DuckDB and ClickHouse have their own ways.
- When closed: `compare.py` has a case with 2, 8 and 32 connections each inserting a row
  and committing (rows a second and the 99th percentile of a commit), run by the VM suite
  `compare-write` on both disks, with the figures in `docs/experiments/engine-comparison.md`.
