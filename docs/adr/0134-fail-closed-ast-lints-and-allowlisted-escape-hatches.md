# ADR-0134 — Fail-closed AST linting and allowlisted production lint escape hatches

- **Status:** accepted
- **Created:** 2026-12-28
- **Related:** [ADR-0011](0011-deterministic-io-and-simulation.md), [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md), [ADR-0119](0119-automated-trait-conformance-registry-wrapper.md), [ADR-0126](0126-compact-32-byte-error-layout-enum-generated.md)

## Context

Static `cargo xtask check-disallowed` rules enforce deterministic I/O seams, memory accounting,
lock discipline, and error-handling invariants across the workspace. Earlier `syn`-based lints
returned an empty violation set when a file failed to parse (fail-open), and production code could
silently bypass `clippy.toml` bans with ad-hoc `#[allow(clippy::disallowed_methods)]` or
`#[allow(clippy::disallowed_types)]` attributes.

## Decision

Make workspace static governance fail closed and centrally govern every production lint escape
hatch in `cargo xtask check-disallowed`:

1. **Fail-closed AST parsing:** Every `syn`-based lint in `tools/xtask/src/lint/` returns an
   explicit `Err` (with file path and parse diagnostic) on `syn::parse_file` failure instead of
   silently reporting zero violations.
2. **Allowlisted escape hatches:** Production `#[allow(...)]` / `#[expect(...)]` attributes
   suppressing `clippy::disallowed_methods`, `clippy::disallowed_types`, or `result_large_err` are
   forbidden unless the file appears in an explicit, audited `xtask` allowlist (matching the
   audited `unsafe` module allowlist).

## Alternatives considered

- **Fail-open parsing on syntax errors:** Masks broken rules when newer Rust syntax enters a file
  before `syn` is updated.
- **Unrestricted per-site `#[allow(...)]` with code review:** Lets banned OS-seam calls
  (`std::fs`, wall-clock time, untracked allocations) creep back into production crates unnoticed.

## Consequences

- New Rust syntax that `syn` cannot parse fails CI loudly until `xtask` is updated, preventing
  silent lint blind spots.
- Every production bypass of a workspace lint ban is visible in one audited table in `tools/xtask`.

*Current specification:* [Crates, Errors & Static Gates](../internals/crates-and-errors.md).
