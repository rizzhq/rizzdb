---
id: ISS-htf2
title: "Harden push CI and nextest timeouts for shuttle, diff, and compat harnesses"
status: done
priority: P2
depends: []
created: 2026-12-17
closed: 2026-12-17
---

# ISS-htf2 — Harden push CI and nextest timeouts for shuttle, diff, and compat harnesses

## Goal

During `MS-0039`, enabling `ADR-0082` row locks triggered five `nightly.yml` round-trips because:
1. Push CI only runs `cargo check` (not `cargo test`) for `--cfg shuttle` even though all 13
   `shuttle_` tests finish in ~3 s;
2. `.config/nextest.toml`'s `default` and `differentials` profiles have no per-test `slow-timeout`
   `terminate-after`, so a single-threaded diff hook self-deadlock hung 4 nightly jobs for 30+ min;
3. Push CI skips `rizzdb-bench::slow` (`eshop`, `experiments`), `rizzdb-txn::diff`, and
   `scripts/verify-pg-compat.py` (which duplicated Hermitage helpers separately from
   `scripts/hermitage_elle.py`).

When this issue closes:
- `.config/nextest.toml` sets a bounded `slow-timeout` with `terminate-after` on `default` and
  `differentials` profiles so hung tests fail fast instead of stalling CI jobs for 30+ minutes.
- Push CI (and `scripts/check-closeout.py --pre-push`) runs the ~3 s `shuttle_` suite when
  `rizzdb-txn` changes.
- Shared Hermitage helpers are deduplicated between `scripts/hermitage_elle.py` and
  `scripts/verify-pg-compat.py`, and fast smoke coverage catches DML conflict/lock regressions in
  `eshop` and `diff` harnesses on push before `nightly.yml`.

## Outcome

- Added `slow-timeout = { period = "60s", terminate-after = 4 }` to `[profile.default]` and
  `[profile.differentials]` in `.config/nextest.toml` (asserted in `check_closeout_test.py`) so
  deadlocked tests fail fast in 4 minutes instead of stalling CI jobs for 30+ minutes.
- Fixed `crates/rizzdb-txn/src/close.rs` to use `shuttle::thread_local!` for `GATE_DEPTH` under
  `cfg(shuttle)`, and switched push CI (`cfg-checks` in `.github/workflows/ci.yml`) and
  `scripts/check-closeout.py --pre-push` from `cargo check` to executing the full 13-test
  `shuttle_` suite (`cargo test -p rizzdb-txn --lib shuttle_`).
- Removed the duplicated inline Hermitage block (`G1a`, `G1b`, `P4`, `G-single`) from
  `scripts/verify-pg-compat.py` so all Hermitage checks run solely through
  `scripts/hermitage_elle.py` (with `eshop-analytics`, `dml.json`, `row_locks`, and `shuttle_`
  running on every push via `ISS-kfga` and `ISS-htf2`).
- Verified locally: `scripts/check-scripts.py` (26/26 + `shellcheck`), `cargo fmt --check`,
  `cargo xtask check-disallowed`, and `cargo test -p rizzdb-txn --lib shuttle_` (13/13 passed).


