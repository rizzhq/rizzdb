# ADR-0119 — Automated trait conformance registry, wrapper-forwarding enforcement, and fail-closed static protocol gates

- **Status:** accepted
- **Created:** 2026-12-28
- **Amends:** [ADR-0011](0011-deterministic-io-and-simulation.md), [ADR-0019](0019-lock-hold-invariant.md), [ADR-0024](0024-narrow-table-storage-traits.md), [ADR-0066](0066-frontend-query-limits-table-and-iterative.md), [ADR-0067](0067-pull-based-row-cursors-for-key-and-ordered-index.md), [ADR-0089](0089-out-of-row-blob-storage-for-large-values.md), [ADR-0107](0107-unified-segmentedindexstore-and-retryable.md), [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md)
- **Related:** [ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md), [ADR-0126](0126-compact-32-byte-error-layout-enum-generated.md)

## Context

RizzDB relies on trait seams (`Vfs`, `VfsFile`, `VfsReadFile`, `Clock`, `Executor`, `SegmentDelta`,
`SegmentReader`, `SegmentCache`, `SegmentFamily`, `DerivedIndexStore`, `DocLenVisitor`,
`TableReader`, `ApplySink`, `Gc`, `BlobReader`, `ReplayTarget`, `CatalogView`, `Storage`, `Reader`,
`Resources`, `Charge`, `LockModeOps`, `HistoryTarget`) and static `cargo xtask check-disallowed`
rules ([ADR-0011](0011-deterministic-io-and-simulation.md), [ADR-0019](0019-lock-hold-invariant.md), [ADR-0066](0066-frontend-query-limits-table-and-iterative.md), [ADR-0067](0067-pull-based-row-cursors-for-key-and-ordered-index.md), [ADR-0089](0089-out-of-row-blob-storage-for-large-values.md), [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md)) to keep determinism,
memory bounds, and storage invariants intact. Prior to this decision:

1. New trait implementations and delegating wrappers could ship without joining their trait's
   parameterized contract suite or without forwarding defaulted methods (e.g. `CheckedReadFile`
   silently inheriting `VfsReadFile::will_need`'s no-op default).
2. `syn`-based rules in `tools/xtask/src/lint/memory_rules.rs` returned an empty violation set on
   parse errors (fail-open), skipped enum variants, missed catch-all ident arms (`other => 0`),
   omitted several production crates across `slot`/`whole_range_reads`/`std_locks`/`memory_accounting`,
   and checked `budgeted_blob_reads` via a manual opt-in file list.
3. Escape hatches (`#[allow(clippy::disallowed_methods)]` / `disallowed_types`) and several OS
   filesystem entry points (`Path::exists`, `File::options`, `std::fs::canonicalize`) had no static
   allowlist or ban.

## Decision

1. **Fail-closed AST parsing:** Every `syn`-based lint in `tools/xtask/src/lint/` fails closed
   (`Err` with file path and parse error) on `syn::parse_file` failure rather than silently
   returning zero violations.
2. **Trait conformance registry (`tools/xtask/src/lint/trait_rules.rs`):** Maintain a declarative
   registry of regulated contract traits (`REGULATED_TRAITS`) enforced by `cargo xtask
   check-disallowed`:
   - Fail-closed `syn` AST discovery finds every production and shared test-infra
     `impl <Trait> for <Type>` across `crates/*/src/` (and `tests/model/src/`).
   - CI fails if any discovered `(file, Type)` is missing from the trait's enrolled conformance list
     (or explicit documented exemption), if any enrolled entry is stale (no live `impl`), or if the
     named conformance test file does not exist or does not reference the enrolled type.
3. **Wrapper-forwarding completeness (`FORWARDING_WRAPPERS`):** For designated delegating wrappers
   (e.g., `CheckedVfs`, `CheckedFile`, `CheckedReadFile`, `BudgetedBlobReader`, `SoftResources`),
   `xtask` parses the trait's full method list (including defaulted methods) and fails CI if the
   wrapper omits any method not explicitly listed as intentionally unforwarded.
4. **Zero-blind-spot crate coverage & escape-hatch governance:**
   - Extend `untracked_struct_collections` to `enum` variants (`visit_item_enum`), extend
     `byte_estimator_wildcards` to catch-all ident arms (`other => 0`) across all production crates,
     add `MAX_WINDOWS` to `query_limits`, cover all relevant production crates in `slot`,
     `whole_range_reads`, `std_locks`, and `memory_accounting`, and switch `budgeted_blob_reads`
     to crate-wide opt-out with a minimal allowlist.
   - Add `std::path::Path::exists`, `std::fs::File::options`, and `std::fs::canonicalize` to
     `clippy.toml`, and govern production `#[allow(clippy::disallowed_methods | disallowed_types)]`
     through an explicit per-file allowlist in `xtask` (matching `Lint::unsafe_code`).

## Alternatives considered

- **Runtime-only trait registration (inventory/linkme):** Adds proc-macro / linker dependencies
  ([ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md)) and cannot check wrapper method forwarding or test-file enrollment at lint time.
- **Manual code-review checklists for new trait impls:** Already failed in practice (e.g.
  `CheckedReadFile::will_need`, `ReadOnlyOverlayVfs`, `LoomVfs`, `FtsDelta`).

## Consequences

- **Easier:** Adding a new storage, VFS, clock, executor, segment family, or wrapper implementation
  automatically surfaces missing contract tests and dropped defaulted methods on the first local
  `cargo xtask check-disallowed` run.
- **Harder:** Adding a new production `impl` of a regulated trait or a new production
  `#[allow(clippy::disallowed_methods)]` requires updating the corresponding conformance suite /
  registry entry in the same commit.
- **Revisit:** Whenever a new core trait family or delegating wrapper is introduced (enroll it in
  `tools/xtask/src/lint/trait_rules.rs`).

## Amendments

### 2026-12-30

Hardened attribute governance and OS-seam coverage in `tools/xtask/src/lint/trait_rules.rs`,
`clippy.toml`, and root `Cargo.toml`:
- `disallowed_allow_attrs` now catches `allow`, `expect`, and non-test `cfg_attr(..., allow|expect)`
  forms (closing `#[expect(clippy::disallowed_methods)]` and `#[cfg_attr(all(), allow(...))]`
  bypasses).
- Added zero-allowlist `forbidden_prod_lint_attrs` blocking production suppressions of
  `result_large_err`, `unwrap_used`, `todo`, `unimplemented`, `dbg_macro`, and
  `undocumented_unsafe_blocks`.
- Expanded `clippy.toml` `disallowed-methods` with `std::fs::{File::create_new, hard_link,
  remove_dir, symlink_metadata, set_permissions, exists}`, `std::path::Path::{try_exists, is_file,
  is_dir, metadata, symlink_metadata, canonicalize, read_dir}`, `std::thread::{sleep, park,
  park_timeout}`, and `std::process::Command::new` (50/50 paths verified by the disallowed fixture),
  and added workspace Clippy denials `exit`, `mem_forget`, `undocumented_unsafe_blocks`, and
  `unimplemented` plus crate-wide `#![deny(clippy::expect_used)]` on `rizzdb-server`.
