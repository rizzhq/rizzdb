---
id: ISS-0ctk
title: "Add configurable write-set spill threshold knob to rizzdb-server for real-FS chunked crash tests"
status: planned
priority: P2
depends: []
created: 2026-12-22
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
