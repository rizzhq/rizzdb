---
id: ISS-0017
title: "Verification gaps"
status: planned
priority: P2
milestone: MS-0009
depends: [ISS-0043, ISS-0051]
created: 2026-12-03
---

# ISS-0017 — Verification gaps

## Goal

- Multi-writer crash loops (group commit with concurrent writers, `bulk_load`, `CREATE INDEX`,
  and `checkpoint`) and black-box concurrency history checker.
- Extend `tests/model` `Op` enum and crash loops to cover `BulkLoad`, `FtsIndex`,
  `JsonBitmapIndex`, `JsonShredded`, and `CREATE`/`DROP`/`ALTER TABLE` (closing the Stratum-B
  verification gap identified in the 2026-12-09 reviews).
- Fuzzing of WAL, manifest and run decoders (coordinated with `ISS-mgj2`); Miri / sanitizer runs.
- Additional loom models (backup vs. cleanup/close, block cache, real index build, `bulk_gate`,
  registry races).
- Stronger `SimVfs` fault injection (bit rot on synced data, persistent `ENOSPC`, errors on
  create/rename/read/open, and fixing `SimFile::name` across `wal-spare -> wal-` renames so
  `fail_syncs_matching("wal-")` covers spare-rolled WAL segments); self-maintaining crash-loop
  seeds (replace the 6 fragile magic seeds in `crash_loop.rs` — `SEED_LSM`, `PIN_REFERENCE*`,
  `PIN_LSM*`, backup — that shift whenever VFS/engine op counts change with deterministic
  halt-targeting or a built-in `--find-pin` mode in `rizzdb-experiment`).
- From the suggestion box (2026-11-26 to 2026-11-29):
  - ADR-0011 decides a seeded deterministic executor for all simulation concurrency; none
    exists (tests call `Engine::maintain` or step manual executors): build it, or supersede
    that decision.
  - The LSM `stall_timeout` is 60 s of real time, so a seed that halts the device turns a 5 s
    crash test into a 7–9 minute one that still passes (seed 10646864465736333409): a
    simulated clock for it, and a test history that runs long prints its seed.
  - Test hooks so tests run end to end instead of calling internals: a `TestHooks`
    before-attach hook for index builds (an attach overflow, a non-empty attach tail in one
    build instead of up to 100 rebuilds), and a `ReadFaults` armed for one method (a failed
    uniqueness probe alone).
  - A `locks::assert_held` beside `locks::ranked`, so "this runs with X held" is checked where
    a doc says it.
  - Loom models report the number of interleavings explored (`LOOM_LOG` or a counter), so a
    rewiring's effect on coverage is visible; `rizzdb-log` joins the loom command.
  - A variant of `check_bitmap_index_fresh` that compares only the bitmaps of clean rows, so
    the crash loop can check an index after ordinary commits.
