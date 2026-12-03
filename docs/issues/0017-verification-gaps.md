---
id: ISS-0017
title: "Verification gaps"
status: planned
priority: P2
milestone: verification
depends: []
---

# ISS-0017 — Verification gaps

## Goal

- Multi-writer crash loops (group commit with concurrent writers) and black-box concurrency
  history checker.
- Fuzzing of WAL, manifest and run decoders; Miri / sanitizer runs.
- Additional loom models (backup vs. cleanup/close, block cache, real index build, registry
  races).
- Stronger `SimVfs` fault injection (bit rot on synced data, persistent `ENOSPC`, errors on
  create/rename/read); self-maintaining crash-loop seeds.
