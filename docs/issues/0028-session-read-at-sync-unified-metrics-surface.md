---
id: ISS-0028
title: "`Session::read_at`/`sync` & unified metrics surface"
status: done
priority: P2
milestone: MS-0007
depends: [ISS-0008, ISS-0015]
split-from: ISS-0015
closed: 2026-12-06
---

# ISS-0028 — `Session::read_at`/`sync` & unified metrics surface

## Goal

- Expose `Session::read_at` and `Session::sync` on `rizzdb`; unified metrics and observability
  surface.
- From the suggestion box (2026-11-28): a counter of GC passes (not only over-budget ones)
  and a "WAL bytes retained" accessor beside `wal_appended_bytes`, readable by a harness at a
  window's ends.

## Outcome

- Added `Session::read_at`, `Session::sync`, `Session::visible_ts`, and `Session::metrics` on
  `rizzdb-txn`, matching `Engine` semantics and returning `Error::Closed` after close.
- Added unified `EngineMetrics` (`BlockCacheMetrics`, `IndexMetrics`, `RetentionStats` with
  `gc_passes`, `wal_appended_bytes`, `wal_retained_bytes`, `LsmStats`) in `rizzdb-txn`, and
  `DatabaseMetrics` with Prometheus text exposition (`to_prometheus`) and compact JSON
  (`to_json`) formatters in `rizzdb`.
- Exposed `Timestamp`, `Session`, `Database::{visible_ts, sync, query_at, session, metrics}`,
  and `Connection::{commit_ts, sync, read_at, visible_ts, metrics}` on `rizzdb`.
- Verified with `rizzdb::session_and_metrics` (3/3), `rizzdb-txn`
  `session_read_at_sync_and_metrics_follow_close_and_gc`, `clippy` (`--all-targets` and
  `--lib --bins`), `cargo doc -D warnings`, and `cargo xtask check-disallowed`.
