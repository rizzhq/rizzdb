---
id: ISS-zgnp
title: "Add Shuttle concurrency testing over EngineInner and SimVfs"
status: done
priority: P2
depends: []
created: 2026-12-11
adrs: [ADR-0011]
closed: 2026-12-11
---

# ISS-zgnp — Add Shuttle concurrency testing over EngineInner and SimVfs

## Goal

`loom` exhaustively verifies extracted weak-memory atomic/lock protocols (`rizzdb-log`,
`rizzdb-txn`, `rizzdb-lsm`, `rizzdb-index`), but cannot drive the full production `EngineInner`
because of state-space explosion and incompatible `loom::sync::Arc`. Cross-subsystem races across
MVCC FCW, two-horizon GC, direct `bulk_load`, online `backup`, `DROP INDEX` vs. compaction, and
`Engine::close` previously relied on OS-thread stress tests or manual hook points.

Add a zero-production-overhead `--cfg shuttle` concurrency backend alongside `--cfg loom`:
- `rizzdb_base::sync` switches sync primitives and engine-level locks (`EngineMutex` /
  `EngineCondvar`) to `shuttle::sync` under `--cfg shuttle` (preserving per-fiber `SECTION`,
  `ROLLOVER`, and lock-rank `HELD` debug checks via `shuttle::thread_local!`), while remaining
  pure `std::sync` in normal and `--cfg loom` builds (`ADR-0050`).
- Provide a deterministic PCT runner (`rizzdb_base::sync::check_pct`, seed-reproducible via
  `RIZZDB_SEED`) and 5 production-engine Shuttle tests directly over `EngineInner` + `SimVfs`
  covering MVCC FCW + two-horizon GC, direct `bulk_load` vs. writers/checkpoint, online `backup`
  vs. direct `bulk_load`, `DROP INDEX` vs. compaction, and `Engine::close` vs. commits/backup.
- Wire `shuttle` into `nightly.yml`, `scripts/check-closeout.py`, `tools/xtask`, `ADR-0011`,
  `docs/testing.md`, `AGENTS.md`, and `README.md`, and record deferred protocol model-checker
  notes in `MS-0025`, `ISS-0021`, and `ISS-0023`.

## Outcome

Added full-engine deterministic PCT concurrency testing under `--cfg shuttle` (`ADR-0011` amended)
and recorded deferred protocol model-checking notes for replication and SSI:

- **Sync seam (`crates/rizzdb-base`, `crates/rizzdb-log`, `crates/rizzdb-txn`):** Added
  `shuttle = "0.9"` strictly under `[target.'cfg(shuttle)'.dependencies]` (`Cargo.toml`,
  `rizzdb-base`, `rizzdb-log`, `rizzdb-txn`; zero extra crates in normal or `--cfg loom` builds,
  `ADR-0050`). Added `EngineMutex` / `EngineMutexGuard` / `EngineCondvar` aliases in
  `rizzdb_base::sync`, per-fiber `shuttle::thread_local!` for `SECTION` / `ROLLOVER` / lock-rank
  `HELD` in `rizzdb-base/src/locks.rs`, `SimVfs` shuttle mutex support in `rizzdb-log/src/sim.rs`,
  and wired engine-level locks (`CommitSection`, `priority_gate`, `manifest`, `gc`,
  `checkpoint_run`, `LsmAuthority`, `FullStateDurability`, `RowCache`) to participate in Shuttle
  scheduling.
- **Deterministic PCT suite (`crates/rizzdb-txn/src/shuttle_tests.rs`):** Added
  `rizzdb_base::sync::check_pct` (stable per-test default seed overridable via `RIZZDB_SEED`,
  `SHUTTLE_ITERATIONS`, and `SHUTTLE_LOG`) and 5 production-engine Shuttle tests (700 total PCT
  depth-3 schedules over `EngineInner` + `SimVfs`, passing in `0.44 s` in `--release`):
  `shuttle_mvcc_fcw_two_horizons_and_crash`,
  `shuttle_bulk_load_races_mvcc_writer_and_checkpoint_crash`,
  `shuttle_online_backup_races_direct_bulk_load_and_writer`,
  `shuttle_drop_index_races_compaction_and_writers`, and
  `shuttle_close_races_commits_and_backup`. Validated via live mutation checks that disabling
  `ConflictTable::record_bulk_load` (`0.29 s`) or `manifest.has_active_holds()` (`0.37 s`) is
  caught deterministically without manual test hooks.
- **Tooling, CI & docs:** Updated `tools/xtask` (`BASE_OUT` DAG allowlist + `count.rs` test-file
  registry), `.github/workflows/nightly.yml` (`shuttle` step in `full`), `scripts/check-closeout.py`
  + `scripts/tests/check_closeout_test.py`, `ADR-0011`, `docs/testing.md`, `AGENTS.md`, and
  `README.md`. Added deferred formal model-checker notes (TLA+ with `tlx`/`Manyan`/TLC, Stateright
  over Sans-I/O Rust, Quint + `quint-connect`) to `MS-0025`, `ISS-0021`, and `ISS-0023`.
- **Verification:** `RUSTFLAGS="--cfg shuttle -D warnings" CARGO_TARGET_DIR=target/shuttle cargo test -p rizzdb-txn --release --lib shuttle_` (`5/5`, `0.44 s`), `RUSTFLAGS="--cfg loom -D warnings" CARGO_TARGET_DIR=target/loom cargo test -p rizzdb-log -p rizzdb-txn -p rizzdb-lsm -p rizzdb-index --release --lib loom_` (`55/55`), `scripts/check-closeout.py --fast` (`1,415/1,415` tests), `XTASK_NO_CACHE=1 cargo xtask check-disallowed`, `cargo xtask count-lines`, and `CHECK_SCRIPTS_SKIP_SHELLCHECK=1 scripts/check-scripts.py` (shellcheck not run).
