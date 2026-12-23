---
id: ISS-0ctk
title: "Add configurable write-set spill threshold knob to rizzdb-server for real-FS chunked crash tests"
status: done
priority: P2
depends: []
created: 2026-12-22
closed: 2026-12-23
---

# ISS-0ctk — Add configurable write-set spill threshold knob to rizzdb-server for real-FS chunked crash tests

## Goal

`rizzdb-server` hardcodes `DEFAULT_WRITE_SET_SPILL_BYTES = 4 MiB`, so `scripts/real-fs-crash.py`
cannot exercise `KIND_TXN_CHUNK` WAL spilling and direct-L0 publish under real `SIGKILL` + LazyFS
without sending >4 MiB of inline SQL values on every cycle (which bloats LazyFS page-cache
campaigns).

When this closes:
1. `rizzdb-server` exposes a bounded configuration flag (e.g., `--write-set-spill-bytes <n>` or
   explicit env override) wired to `DatabaseConfig` / `EngineConfig::write_set_spill_bytes`.
2. `scripts/real-fs-crash.py` enables a low spill threshold on chunked cycles so real-FS `SIGKILL`
   and LazyFS crash recovery routinely verify `KIND_TXN_CHUNK` commits and orphan chunk cleanup.

## Outcome

- Added `DatabaseConfig::write_set_spill_bytes: Option<usize>` in `crates/rizzdb/src/lib.rs`,
  wired to `EngineConfig::write_set_spill_bytes`.
- Added bounded `--write-set-spill-bytes <n>` (`1024..=1073741824`, i.e. 1 KiB–1 GiB) to
  `crates/rizzdb-server/src/bin/rizzdb-server.rs` with unit tests (`write_set_spill_bytes_bounds`).
- Updated `scripts/real-fs-crash.py` to accept `--write-set-spill-bytes` (default `8192`, `0` for
  server default), forward it to `rizzdb-server`, and emit 16 × 1 KiB inline rows plus 6 × 4.3 KiB
  out-of-row blobs on every 5th cycle so real-FS `SIGKILL` and LazyFS campaigns routinely exercise
  `KIND_TXN_CHUNK` WAL spilling and direct-L0 publishing; updated `scripts/tests/real_fs_crash_test.py`.
- Verified with `scripts/real-fs-crash.py` (`row` 15 cycles + `column` 10 cycles, 0 lost
  acknowledged commits), `scripts/check-scripts.py`, and `scripts/check-closeout.py --pre-push`
  (18/18 steps passed).

