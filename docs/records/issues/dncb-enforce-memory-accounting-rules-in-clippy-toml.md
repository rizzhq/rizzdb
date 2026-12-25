---
id: IS-dncb
title: "Enforce memory accounting rules in clippy.toml and cargo xtask check-disallowed"
status: planned
priority: P1
milestone: MS-0047
depends: [IS-s8mr, IS-cprc]
created: 2026-12-24
adrs: [ADR-0113]
---

# IS-dncb — Enforce memory accounting rules in clippy.toml and cargo xtask check-disallowed

## Goal

Enforce `ADR-0113`'s memory-accounting invariants statically in CI and `--pre-push` so future
operators, codecs, index stores, and server handlers cannot silently reintroduce untracked
`O(N)` allocations or brake-free accounting:

1. **Workspace-internal memory method bans in `cargo xtask check-disallowed` (AST-aware,
   production code only — excludes `#[cfg(test)]` without bloating standalone
   `tests/fixtures/disallowed`):**
   - Disallow `MemoryManager::unlimited` outside tests.
   - Disallow `MemoryManager::reserve_mandatory`, `MemoryGuard::grow_mandatory`, and
     `MemoryGuard::resize_mandatory` outside explicit audited `// mem-mandatory: <reason>` sites
     (startup WAL replay).
   - Disallow `QueryMemoryPool::new` outside tests (production code must bind to the engine
     `MemoryManager` via `with_manager` / `from_manager`).
2. **Data-path structural rules in `cargo xtask check-disallowed` (default-on crate coverage +
   small explicit allowlist):**
   - **Data-path struct collection fields:** across `rizzdb-exec`, `rizzdb-lsm`, `rizzdb-txn`,
     `rizzdb-store`, `rizzdb-index`, and `rizzdb-server` (excluding a small explicit file
     allowlist such as `explain.rs`, `cost.rs`, `testing/`), require `Vec`, `HashMap`,
     `BTreeMap`, `VecDeque`, `HashSet`, and `BTreeSet` fields in production `struct`s to use
     `Tracked*` / `Accounting*` wrappers or carry an explicit `// mem-bounded: <why O(1)/O(schema)>`
     justification marker (mirroring `// thread-local:` and `// lock:`).
   - **Exhaustive byte estimators:** forbid `_ =>` wildcard arms inside `*_bytes` / `approx_bytes`
     functions in `rizzdb-core` and `rizzdb-index` so new enum variants cannot default to `0 B`.
   - **Single `unsafe` allocator site:** keep `unsafe_code()` tightly allowlisted to the audited
     allocator module(s) (`crates/rizzdb-core/src/memory/alloc.rs`, and
     `crates/rizzdb-bench/src/peak.rs` if kept).
3. **Tests:** fixture-backed unit tests in `tools/xtask/src/lint/tests.rs` proving every new rule
   flags violations and accepts valid allowlisted / `// mem-bounded:` / `// mem-mandatory:` code.
