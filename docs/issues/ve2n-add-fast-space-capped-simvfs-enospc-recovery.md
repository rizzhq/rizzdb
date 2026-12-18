---
id: ISS-ve2n
title: "Add fast space-capped SimVfs ENOSPC recovery test to profile.ci"
status: planned
priority: P2
depends: []
created: 2026-12-18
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
