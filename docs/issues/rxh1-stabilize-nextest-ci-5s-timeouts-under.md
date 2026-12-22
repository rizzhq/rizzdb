---
id: ISS-rxh1
title: "Stabilize nextest ci 5s timeouts under virtualized fsync and surface lsm_campaign pre-push regressions"
status: planned
priority: P2
depends: []
created: 2026-12-22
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
