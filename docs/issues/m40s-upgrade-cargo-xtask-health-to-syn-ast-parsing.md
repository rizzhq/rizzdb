---
id: ISS-m40s
title: "Upgrade cargo xtask health to syn AST parsing with cognitive complexity"
status: done
priority: P2
depends: []
created: 2026-12-23
closed: 2026-12-23
---

# ISS-m40s — Upgrade cargo xtask health to syn AST parsing with cognitive complexity

## Goal

`cargo xtask health` previously analyzed Rust files using only `proc-macro2` token scanning,
which (a) only excluded inline `#[cfg(test|loom|shuttle)] mod ...` blocks and counted standalone
`#[cfg(test)]` helper items as production code, (b) matched `VfsReadFile` mentions anywhere in a
file (including `use` imports and trait parameters) instead of actual struct/enum fields and
`.open_read()` call sites, and (c) could not distinguish flat `match` dispatch from deeply nested
control-flow spaghetti.

Upgrade `tools/xtask/src/health.rs` to parse every core `.rs` file with `syn::parse_file` +
`syn::visit::Visit` (dev-tool crate only; `syn 2.0.119` already present in `Cargo.lock`, zero
production crate impact), compute SonarSource Cognitive Complexity alongside function LOC, exclude
all item-level `#[cfg(test|loom|shuttle)]` items cleanly, and refresh the measured baseline in
`docs/readiness-rubric.md`.

## Outcome

- Added `syn = { version = "2", default-features = false, features = ["full", "visit", "parsing"] }`
  to `tools/xtask/Cargo.toml` (with `[profile.dev.package.syn] opt-level = 2; debug = false` in
  workspace `Cargo.toml`).
- Rewrote `tools/xtask/src/health.rs` to walk the full Rust AST via `FileAstVisitor` and
  `FnBodyVisitor`:
  - Recursively filters item-level `#[cfg(test|loom|shuttle)]` predicates (`all`/`any`/`not`) on
    `mod`, `fn`, `impl`, `trait`, `struct`, `enum`, `const`, and `static` (removing ~830 lines of
    misattributed standalone test-helper code across the 12 core crates).
  - Computes SonarSource Cognitive Complexity (`Cog p95 (>25)` in Markdown/JSON and top-5
    cognitive-complexity functions per `--subsystem <slug>`), distinguishing flat `match` dispatch
    (e.g. `infer_func_type`: 261 LOC, `cog=36`) from deeply nested hotspots (`eval_scalar`: `cog=736`,
    `recovery.rs::apply`: `cog=515`, `bind_select_after_from`: `cog=342`,
    `verify_cross_structures_with_vfs`: `cog=318`, `eval_partition`: `cog=190`).
  - Counts `.unwrap()`/`.expect()` via `ExprMethodCall`, `panic!`/`todo!`/`unimplemented!` via
    AST macros, and `VfsReadFile` struct/enum fields + `.open_read()` calls (28 exact sites across
    the 12 core crates, zero import/parameter false positives).
  - Retains `proc-macro2` 60-token normalized shingling for DRY clone detection while stripping
    all AST-excluded test-item ranges, `#[doc = ...]`, and `use ...;` blocks.
- Updated `docs/readiness-rubric.md` with the new AST-measured baseline (`191,846` prod LOC, 260
  files, 7 open oracle gaps after `ISS-6tzv`).
- Verified with `cargo test -p xtask` (25/25 passing), `cargo clippy -p xtask --all-targets -- -D warnings`,
  `cargo xtask health --check-coverage` (0.12s, 260 files / 0 unassigned), and full
  `scripts/check-closeout.py --pre-push`.
