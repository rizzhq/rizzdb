---
id: IS-dncb
title: "Enforce memory accounting rules in clippy.toml and cargo xtask check-disallowed"
status: done
priority: P1
milestone: MS-0047
depends: [IS-s8mr, IS-cprc]
created: 2026-12-24
adrs: [ADR-0113]
closed: 2026-12-25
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

## Behavior

- **New AST-aware lint module [`tools/xtask/src/lint/memory_rules.rs`](file:///home/antigravity/rizzhq/rizzdb/tools/xtask/src/lint/memory_rules.rs) wired into `cargo xtask check-disallowed` (`tools/xtask/src/lint/runner.rs`):**
  1. **`memory_method_bans`** (296 production files; fixture `tests/fixtures/memory/methods.rs`,
     5/5 flagged): bans `MemoryManager::unlimited` and `QueryMemoryPool::new` in production code
     outside tests/defining modules, and requires an explicit `// mem-mandatory: <reason>` marker
     on `reserve_mandatory`, `grow_mandatory`, and `resize_mandatory` calls.
  2. **`byte_estimator_wildcards`** (49 production files across `rizzdb-core` & `rizzdb-index`;
     fixture `tests/fixtures/memory/wildcards.rs`, 2/2 flagged): forbids `_ =>` wildcard arms inside
     integer-returning `*_bytes` / `approx_bytes` functions so new enum variants cannot silently
     default to `0 B`.
  3. **`untracked_struct_collections`** (196 production files across
     `rizzdb-{exec,lsm,txn,store,index,server}` excluding a 9-file non-data-path allowlist;
     fixture `tests/fixtures/memory/structs.rs`, 7/7 flagged): requires raw `Vec`, `HashMap`,
     `BTreeMap`, `VecDeque`, `HashSet`, and `BTreeSet` fields in production `struct`s to use
     `Tracked*`/`Accounting*` wrappers (or 2-arg allocator-parameterized `Vec<T, Alloc>`) or carry
     an audited `// mem-bounded: <reason>` justification marker.
  4. **Single `unsafe` allocator site:** already enforced by `Lint::unsafe_code()` across all 553
     files (`crates/rizzdb-core/src/memory/alloc.rs` is the sole `#![allow(unsafe_code)]` file).
- **Real defects caught & fixed by the new lints:**
  - Removed the unmetered `rizzdb_log::blob::read_blob()` helper that constructed
    `MemoryManager::unlimited()` in production (`verify/cross.rs` and test helpers migrated to
    `read_blob_metered`).
  - Eliminated `_ => 0` / `_ => 16` wildcards in `crates/rizzdb-index/src/segment/bitmap.rs`
    (`value_heap_bytes` and `estimate_encoded_entry_bytes`), delegating both to exhaustive
    `Value::heap_bytes()` so `Value::Array` heap payloads are accounted accurately.
  - Audited and annotated 288 bounded/metered production structs across 113 files with explicit
    `// mem-bounded: <reason>` invariants.
  - Restored `crates/rizzdb-core/proptest-regressions/batch.txt` accidentally removed during
    `IS-p090`.

## Tests

- `tests/fixtures/memory/{methods.rs, wildcards.rs, structs.rs}`: verified automatically on every
  `cargo xtask check-disallowed` run (`5/5`, `2/2`, `7/7` exact line match) and in
  `lint::tests::every_rule_reports_exactly_its_fixture_lines`.
- `tools/xtask/src/lint/tests.rs::memory_accounting_rules_handle_multiline_nested_and_marker_cases`:
  tests multi-line method calls, `Pat::Or` wildcards, non-estimator `parse_bytes` exemptions,
  allocator-parameterized `Vec<u8, AccountingAlloc>`, and nested raw collections (`Vec<Vec<u8>,
  AccountingAlloc>`, `(u64, BTreeSet<u64>)`).

## Outcome

- Enforced all `ADR-0113` static memory-accounting invariants in `cargo xtask check-disallowed`
  (method bans, exhaustive byte estimators, data-path struct collection fields, single `unsafe`
  allocator site) with fixture-backed unit tests.
- Fixed two real production accounting bypasses uncovered by the new rules (`read_blob` unlimited
  wrapper and `bitmap.rs` `_ =>` wildcards missing `Value::Array`).
- Verified with `cargo test -p xtask` and `scripts/check-closeout.py --pre-push`.

