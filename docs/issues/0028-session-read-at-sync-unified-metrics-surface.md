---
id: ISS-0028
title: "`Session::read_at`/`sync` & unified metrics surface"
status: planned
priority: P2
milestone: MS-0007
depends: [ISS-0008, ISS-0015]
split-from: ISS-0015
---

# ISS-0028 — `Session::read_at`/`sync` & unified metrics surface

## Goal

- Expose `Session::read_at` and `Session::sync` on `rizzdb`; unified metrics and observability
  surface.
- From the suggestion box (2026-11-28): a counter of GC passes (not only over-budget ones)
  and a "WAL bytes retained" accessor beside `wal_appended_bytes`, readable by a harness at a
  window's ends.
