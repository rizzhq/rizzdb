---
id: ISS-rxh1
title: "Stabilize nextest ci 5s timeouts under virtualized fsync and surface lsm_campaign pre-push regressions"
status: done
priority: P2
depends: []
created: 2026-12-22
closed: 2026-12-23
---

# ISS-rxh1 — Stabilize nextest ci 5s timeouts under virtualized fsync and surface lsm_campaign pre-push regressions

## Goal

On 2-vCPU cloud devboxes with virtualized `/tmp` `fsync` latency, `[profile.ci]`'s 5 s
`slow-timeout` (`terminate-after = 1`) causes intermittent pre-push timeouts on disk-backed
`StdVfs` and `rizzdb-bench::fast` tests (`implicit_txn`, `facade_and_server`, `bulk_load`,
`ltm_oracle_smoke`), costing full `--pre-push` reruns even when tests pass in ~0.35–2.2 s in
isolation. In addition, `rizzdb-txn::diff` (`lsm_campaign`) is excluded from `--pre-push`, so
LSM compaction-assumption regressions only surface in `nightly.yml`.

When this closes:
1. `scripts/check-closeout.py` and `.config/nextest.toml` eliminate spurious 5 s virtualized-disk
   timeouts (e.g., via a dedicated fsync-serialized test-group, slightly higher `terminate-after`
   for disk-backed tests, or opt-in/auto `TMPDIR=/dev/shm` tmpfs staging when `/dev/shm` is
   available and has headroom).
2. A fast smoke subset of `lsm_campaign` (or `--pre-push` check) surfaces direct-L0 / compaction
   expectation breaks before push.

## Outcome

- Added `detect_shm_tmpdir` to `scripts/check-closeout.py` so Linux runs without a caller-set
  `TMPDIR` automatically stage a per-run tmpfs directory under `/dev/shm` (when writable with at
  least 512 MiB free; opt-out via `CHECK_CLOSEOUT_NO_SHM_TMPDIR=1`) and remove it on exit, plus
  unit tests in `scripts/tests/check_closeout_test.py`.
- Updated `.config/nextest.toml` `[profile.ci.overrides]` to cover `rizzdb-bench::fast` and
  `rizzdb-txn::fast::real_fs_durability` alongside the other `StdVfs` integration suites with
  `threads-required = 2` and `slow-timeout = { period = "2s", terminate-after = 5 }`, keeping the
  strict 1 s / 5 s budget on all in-memory and `SimVfs` fast tests.
- Added `lsm::direct_l0_and_intra_l0_compaction_smoke` in `crates/rizzdb-txn/tests/fast/lsm.rs`
  (runs in ~0.09 s under `[profile.ci]`) to catch direct-L0 and intra-L0 merge compaction
  assumption breaks before push.
- Verified with `scripts/check-scripts.py` and `scripts/check-closeout.py --pre-push` (18/18 steps
  passed in 184.8 s with zero timeouts and no manual `TMPDIR`).

