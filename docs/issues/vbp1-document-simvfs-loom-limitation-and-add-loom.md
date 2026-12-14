---
id: ISS-vbp1
title: "Document SimVfs Loom limitation and add Loom-safe in-memory Vfs test helper"
status: planned
priority: P2
milestone: MS-0031
depends: []
created: 2026-12-14
---

# ISS-vbp1 — Document SimVfs Loom limitation and add Loom-safe in-memory Vfs test helper

## Goal

`SimVfs` uses `std::sync::Mutex`, so calling it from `#[cfg(loom)]` concurrency models mutates
file state outside Loom's causal graph and triggers spurious Store-Load reorderings on adjacent
atomics. Document this constraint in `docs/testing.md` and provide a shared Loom-instrumented
in-memory `Vfs` test helper so new `loom` models do not reinvent ad-hoc mock VFS stubs.
