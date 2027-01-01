# ADR-0136 — Module-level panic-free Clippy denials on untrusted boundaries

- **Status:** accepted
- **Created:** 2026-12-27
- **Related:** [ADR-0105](0105-security-invariants-trust-boundaries-pre-auth.md), [ADR-0116](0116-zerocopy-binary-layouts-and-panic-free-trust.md), [ADR-0117](0117-two-tier-no-std-crate-boundary-for-wire-kernels.md)

## Context

Binary storage decoders, `pgwire` frame parsers, and SQL lexer/parser cursors process untrusted
bytes from disk and network clients. Relying on code review alone to prevent panicking slice
indexing (`buf[i..j]`), `.expect(...)`, `panic!()`, `unreachable!()`, or unchecked integer
overflow allows denial-of-service panics to slip in during routine refactoring.

## Decision

Enforce compile-time panic-freedom at untrusted parser and decoder module boundaries via
module-level Clippy denials:

- Guarded modules (`rizzdb-wire`, storage/wire decoder modules, `rizzdb_server::wire::frame::decode`,
  and `rizzdb_sql::{lexer, parser}` cursor boundaries) carry
  `#[deny(clippy::indexing_slicing, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::arithmetic_side_effects)]`.
- All boundary decoders return structured `Result` / `Option` error values rather than panicking,
  backed by randomized/truncated fuzz tests.

## Alternatives considered

- **Workspace-wide `clippy::indexing_slicing` denial:** High noise in internal algorithm kernels
  and test harnesses where bounds are proven by higher-level invariants.
- **Fuzzing alone without compile-time denials:** Catches panics reactively instead of rejecting
  panicking constructs at compile time on every commit.

## Consequences

- Introducing a panicking index, `.expect()`, or unchecked arithmetic inside any guarded trust
  boundary fails `cargo clippy -- -D warnings` immediately.
- New untrusted decoders (wire protocols, on-disk formats, SQL/text parsers) enroll in the same
  module-level denial attribute at creation.

*Current specification:* [Crates, Errors & Static Gates](../internals/crates-and-errors.md).
