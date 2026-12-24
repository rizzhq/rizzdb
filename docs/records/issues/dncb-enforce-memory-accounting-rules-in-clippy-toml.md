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

1. **`clippy.toml` workspace-wide bans:**
   - Disallow `rizzdb_core::MemoryManager::unlimited` outside tests.
   - Disallow `rizzdb_core::MemoryManager::reserve_mandatory`, `MemoryGuard::grow_mandatory`,
     and `MemoryGuard::resize_mandatory` outside explicit audited `#[allow]` sites (startup WAL
     replay).
   - Disallow `rizzdb_query::QueryMemoryPool::new` outside tests (production code must bind to
     the engine `MemoryManager` via `with_manager` / `from_manager`).
2. **`cargo xtask check-disallowed` (default-on crate coverage + small explicit allowlist):**
   - **Data-path struct collection fields:** across `rizzdb-exec`, `rizzdb-lsm`, `rizzdb-txn`,
     `rizzdb-store`, `rizzdb-index`, and `rizzdb-server` (excluding a small explicit file
     allowlist such as `explain.rs`, `cost.rs`, `testing/`), require `Vec`, `HashMap`,
     `BTreeMap`, `VecDeque`, `HashSet`, and `BTreeSet` fields in production `struct`s to use
     `Tracked*` / `Accounting*` wrappers or carry an explicit `// mem-bounded: <why O(1)/O(schema)>`
     justification marker (mirroring `// thread-local:` and `// lock:`).
   - **Exhaustive byte estimators:** forbid `_ =>` wildcard arms inside `*_bytes` / `approx_bytes`
     functions in `rizzdb-core` and `rizzdb-index` so new enum variants cannot default to `0 B`.
   - **Single `unsafe impl Allocator` site:** keep `unsafe_code()` tightly allowlisted to
     `crates/rizzdb-bench/src/peak.rs` and `crates/rizzdb-core/src/memory/alloc.rs`.
3. **Tests:** fixture-backed unit tests in `tools/xtask/src/lint/tests.rs` proving every new rule
   flags violations and accepts valid allowlisted / `// mem-bounded:` code.
