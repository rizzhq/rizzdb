---
id: ISS-2zwe
title: "Instant Copy-on-Write local database cloning and branching"
status: planned
priority: P1
milestone: MS-0025
depends: []
created: 2026-12-22
---

# ISS-2zwe — Instant Copy-on-Write local database cloning and branching

## Goal

Because RizzDB persists immutable `.run`, `.seg`, and `.blb` files registered in a manifest,
creating an isolated copy of a database for CI, migration dry-runs, local tests, or AI agent
sandboxes should not require copying gigabytes of data:

- Add instant Copy-on-Write (CoW) local database cloning / branching over a consistent MVCC
  snapshot (using OS reflinks / hardlinks where supported, with a safe copy fallback, plus an
  independent manifest and fresh WAL epoch in the target directory);
- Expose the operation through `rizzdb-server` CLI / maintenance surface and the embedded Rust
  `Database` API so parent and clone can diverge, compact, and run GC independently without
  cross-contaminating or corrupting shared immutable files;
- Verify parent/clone isolation, `VERIFY DATABASE` integrity, and crash/recovery safety under
  concurrent writes and compaction.
