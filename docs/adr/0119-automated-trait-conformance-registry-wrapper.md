# ADR-0119 — Automated trait conformance registry and wrapper-forwarding enforcement

- **Status:** accepted
- **Created:** 2026-12-28
- **Related:** [ADR-0011](0011-deterministic-io-and-simulation.md), [ADR-0019](0019-lock-hold-invariant.md), [ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md), [ADR-0089](0089-out-of-row-blob-storage-for-large-values.md), [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md), [ADR-0134](0134-fail-closed-ast-lints-and-allowlisted-escape-hatches.md)

## Context

RizzDB depends on narrow trait seams (`Vfs`, `Clock`, `Executor`, `TableReader`, `ApplySink`,
`SegmentFamily`, `BlobReader`, `Resources`, etc.) for determinism, memory accounting, and
multi-storage parity. Without mechanical checks, new trait implementations can ship without
joining their parameterized contract suite, and delegating wrappers can silently inherit no-op
defaulted methods instead of forwarding them (e.g., `CheckedReadFile` omitting `will_need`).

## Decision

Enforce trait contract enrollment and delegating-wrapper completeness statically in
`cargo xtask check-disallowed` (`tools/xtask/src/lint/trait_rules.rs`):

1. **Trait conformance registry (`REGULATED_TRAITS`):** AST discovery finds every production and
   shared test-infra `impl <Trait> for <Type>`. CI fails if a discovered type is missing from the
   trait's enrolled conformance suite (or explicit exemption), if an enrolled entry is stale, or if
   the named conformance test file does not reference the enrolled type.
2. **Wrapper-forwarding completeness (`FORWARDING_WRAPPERS`):** For designated delegating
   wrappers (`CheckedVfs`, `CheckedReadFile`, `BudgetedBlobReader`, `SoftResources`, etc.),
   `xtask` inspects the trait's full method list (including defaulted methods) and fails CI if the
   wrapper omits any method not explicitly listed as intentionally unforwarded.

## Alternatives considered

- **Runtime registration via `inventory` / `linkme`:** Adds proc-macro or linker dependencies
  (conflicting with [ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md)) and cannot
  verify defaulted-method forwarding or test enrollment at lint time.
- **Manual code-review checklists:** Already missed defaulted methods and newly added VFS/index
  implementations in practice.

## Consequences

- Adding a new implementation of a core seam or a new defaulted method on a wrapped trait
  immediately surfaces missing contract tests or unforwarded methods on the first local `xtask` run.
- New core trait families and delegating wrappers must be enrolled in `trait_rules.rs` in the same
  commit.

*Current specification:* [Crates, Errors & Static Gates](../internals/crates-and-errors.md).
