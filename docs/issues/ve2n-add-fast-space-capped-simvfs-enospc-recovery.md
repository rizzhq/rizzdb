---
id: ISS-ve2n
title: "Add fast space-capped SimVfs ENOSPC recovery test to profile.ci"
status: done
priority: P2
depends: []
created: 2026-12-18
closed: 2026-12-18
---

# ISS-ve2n — Add fast space-capped SimVfs ENOSPC recovery test to profile.ci

## Goal

`scripts/verify-blackbox.py`'s `enospc` scenario runs only in `nightly.yml` (requires passwordless
`sudo mount -t tmpfs` and `psycopg`), and the 32 MiB `SimVfs` mirror in `persisted_crash.rs` lives
in `tests/slow/`, so tight-disk recovery headroom regressions are not caught on push CI.

When this issue closes:
- `crates/rizzdb-txn/tests/fast/` includes a fast (<1s) space-capped `SimVfs` `ENOSPC` crash and
  recovery test exercising segmented FTS + WAL preallocation + tight recovery headroom, running in
  `profile.ci` locally and on every push.

## Outcome

- Added `fts_segments_enospc_crash_and_recovery_tight_headroom_fast` to
  `crates/rizzdb-txn/tests/fast/fts_segments.rs`: fills a 1 MiB `SimVfs` quota with segmented FTS,
  background maintenance (`workers: 2`), and 512 KiB preallocated WAL segments, then verifies
  recovery on two crashed snapshots:
  1. Ultra-tight headroom (`384 KiB < 512 KiB` WAL segment size) exercising tight pre-open WAL
     reclamation and the un-preallocated initial WAL segment fallback.
  2. 50% headroom (`512 KiB`, mirroring `verify-blackbox.py`'s 16 MiB headroom on 32 MiB) with
     `Maintenance::Background { workers: 2 }` and `WalPreallocation::On`, verifying full row and
     FTS recovery, post-restart commit, and clean `Engine::close()`.
- Runs in `0.52–0.57s` standalone (`0.70s` under parallel `profile.ci` load) with zero `SLOW`
  warnings; verified across repeated runs, `RIZZDB_STORAGE=column`, `RIZZDB_LSM_TINY=1`, and
  `./scripts/check-closeout.py --pre-push` (all 14 steps passed).

