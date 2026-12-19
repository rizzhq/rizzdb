---
id: ISS-aysw
title: "Validate the SimVfs durability model on real filesystems: LazyFS, kill -9, fsync failure"
status: done
priority: P1
milestone: MS-0033
depends: []
created: 2026-12-14
adrs: [ADR-0011]
closed: 2026-12-19
---

# ISS-aysw — Validate the SimVfs durability model on real filesystems: LazyFS, kill -9, fsync failure

## Goal

`SimVfs` (ADR-0011) encodes our *assumption* of conservative POSIX durability, and the
weekly crash campaign (`scripts/crash-campaign.py`) runs inside that simulation. Nothing checks
that the assumption matches real filesystems and kernels (ext4/xfs, `fsync` error semantics after
"fsyncgate", directory-entry durability, preallocated WAL files), or that a real
`rizzdb-server` process survives `kill -9` under load.

When this closes: a nightly/weekly job runs `rizzdb-server` on LazyFS (unsynced-data loss on
crash) and kills the process at random points under a write workload, then verifies recovered
state against acknowledged commits; an `fsync`-failure test (e.g. `dm-flakey` or an injected
`StdVfs` error) proves the engine stops or fails safe rather than retrying and reporting
durability; any mismatch between real behavior and `SimVfs` becomes an issue or a `SimVfs`
fidelity fix.

## Outcome

Validated RizzDB's `SimVfs` durability assumptions (`ADR-0011`, amended) against real `StdVfs`
filesystems, real `rizzdb-server` `SIGKILL` crashes, LazyFS unsynced page-cache drops, and
post-"fsyncgate" `fsync` / `sync_dir` failures:

- **Real-FS `kill -9` & LazyFS harness (`scripts/real-fs-crash.py`, unit tests in
  `scripts/tests/real_fs_crash_test.py`):** Drives a real `rizzdb-server` over pure-stdlib TCP
  pgwire with acknowledged `INSERT`/`UPDATE`/`DELETE` (including >4 KiB out-of-row `.blb`
  payloads), periodic `CHECKPOINT`, and racing in-flight commits, kills with `SIGKILL` (plus
  `lazyfs::clear-cache` in `--mode lazyfs`), restarts, and verifies 0 lost acknowledged commits and
  clean `VERIFY DATABASE` / `rizzdb-server verify --json`.
  - **Local 1,000-cycle run (`release-checked` `rizzdb-server`):**
    - Row (`800` cycles): `2,409` acknowledged commits (0 lost), `285` racing committed / `99`
      rolled back (0 torn), `53` checkpoints, `9` verify passes in `75.23 s`.
    - Column (`200` cycles): `576` acknowledged commits (0 lost), `90` racing committed / `24`
      rolled back (0 torn), `13` checkpoints, `3` verify passes in `19.97 s`.
- **Online `verify_no_orphans` concurrency fix caught at cycle 500:** During the 1,000-cycle
  campaign, live `VERIFY DATABASE` flagged an in-flight background flush `.run` file because
  `verify_no_orphans` compared against `manifest.next_file_id` (lease ceiling) instead of
  `Checkpointer::session_first_id()`. Added `Checkpointer::session_first_id()` (`rizzdb-log`) and
  post-`vfs.list()` refresh of `[session_first_id, allocated_next_id)` and latest manifest/transient
  IDs in `crates/rizzdb-txn/src/verify.rs`.
- **Real `StdVfs` fsyncgate & `sync_dir` tests (`crates/rizzdb-txn/tests/fast/real_fs_durability.rs`):**
  Proves on real `StdVfs` that a one-shot WAL `fdatasync` `EIO` returns `CommitOutcomeUnknown`,
  calls `sync_data` exactly once (no Linux fsyncgate retry), immediately poisons the engine, and
  recovers cleanly with `Engine::verify` clean; also verifies `sync_dir` `EIO` and preallocated WAL
  rollover (`StdVfs::prefers_preallocation() == true`) recovery.
- **CI wiring:** Added `real-fs-crash` job to `.github/workflows/nightly.yml` running 1,000 `kill -9`
  cycles (row + column) plus LazyFS cache-drop crash validation whenever `/dev/fuse` is available.

