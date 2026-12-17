---
id: ISS-htf2
title: "Harden push CI and nextest timeouts for shuttle, diff, and compat harnesses"
status: planned
priority: P2
depends: []
created: 2026-12-17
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

