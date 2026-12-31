# ADR-0125 — Typed QueryErrorKind, CancelKind, and single-authority SQLSTATE

- **Status:** accepted
- **Created:** 2026-12-29
- **Amends:** [ADR-0054](0054-sql-checkpoint-and-compact-maintenance.md), [ADR-0058](0058-layered-sql-dialect-postgresql-compatibility.md), [ADR-0100](0100-atomic-pgwire-framing-poison-on-partial-write.md), [ADR-0120](0120-server-cgroup-aware-resource-auto-sizing-and.md)
- **Amended by:** [ADR-0126](0126-compact-32-byte-error-layout-enum-generated.md)
- **Related:** [ADR-0119](0119-automated-trait-conformance-registry-wrapper.md), [ADR-0124](0124-typed-copy-error-enums-on-low-level-storage-and.md)

## Context

Previously, `rizzdb_core::Error::InvalidQuery { message }`, `Error::InvalidSchema { message }`,
`Error::QueryCancelled { reason }`, `Error::Unsupported { message }`, and `Error::Io` carried
unstructured prose that downstream layers re-parsed with substring predicates:

- `crates/rizzdb-server/src/wire/mod.rs` classified ~20 PostgreSQL SQLSTATE codes by checking
  `message.contains(...)`, `.starts_with(...)`, and `.ends_with(...)`. This silently drifted:
  `wire/mod.rs` looked for `"unknown function"`, while `rizzdb-sql` emitted
  `"function {}({}) does not exist"` and `rizzdb-exec` emitted `"unknown scalar function ..."`,
  misreporting `42601` instead of `42883`; `InvalidSchema` matched `"CHECK constraint"`,
  misclassifying constraint-length errors as `2BP01`.
- `crates/rizzdb-server/src/protocol/simple.rs` ran a second string-matching pass on
  `err.to_string()` and smuggled `COPY FROM STDIN` wire-desynchronization SQLSTATEs inside
  `Error::Io { op: "copy_desync", message: "[{code}] {err}" }`, parsed back by
  `extract_copy_desync_sqlstate`.
- `crates/rizzdb-query/src/sql/ddl.rs` matched `Error::Unsupported { message } if message.ends_with("is not an LSM table")`,
  `crates/rizzdb-query/src/sql/mod.rs` matched `message.contains("maximum token limit")`, and
  `crates/rizzdb-server/src/protocol/conn.rs` matched `reason.contains("timeout")` and
  `message.contains("statement timeout")`.

## Decision

1. **Typed kinds directly on `rizzdb_core::Error`:**
   - `Error::InvalidQuery { kind: QueryErrorKind, message: String }` carries a `Copy`, `no_std`
     `QueryErrorKind` enum (default `Syntax`) with `pub const fn sqlstate(self) -> &'static str`
     covering every SQL/protocol query SQLSTATE (`42601`, `42701`, `42702`, `42712`, `42P10`,
     `42803`, `42883`, `42804`, `42P05`, `42P03`, `08P01`, `55000`, `42P06`, `3F000`, `42809`,
     `428C9`, `25P02`, `25001`, `42704`) plus `TokenLimitExceeded`.
   - `Error::InvalidSchema { kind: SchemaErrorKind, message: String }` carries `SchemaErrorKind`
     (`InvalidDefinition` -> `42P16`, `DuplicateColumn` -> `42701`). Dependency blocks on `DROP` /
     `ALTER` return `Error::DependentObjectsStillExist` (`2BP01`) directly.
   - `Error::QueryCancelled { kind: CancelKind, reason: String }` carries `CancelKind`
     (`UserRequest`, `StatementTimeout`, `MemoryPressure`, `Shutdown`) with `sqlstate(self)`
     (`53200` for `MemoryPressure`, `57014` otherwise).
   - `Error::NotAnLsmTable { table: TableId }` replaces the `Error::Unsupported` suffix convention
     for non-LSM tables on LSM maintenance operations.
2. **Typed server transport errors:** `rizzdb-server` replaces `Error::Io { op: "copy_desync", .. }`
   and `extract_copy_desync_sqlstate` with `CopyError::{Engine(Error), Desync(Box<Error>)}` and
   tracks outbound write statement timeouts via `ClientStream::statement_timed_out()`.
3. **Single-authority SQLSTATE dispatch:** `rizzdb_server::wire::sqlstate` and
   `protocol::simple::aborted_sqlstate` dispatch purely on enum variants and `.sqlstate()`, with
   zero string inspection.
4. **Static enforcement:** `cargo xtask check-disallowed` enforces the fail-closed `syn`-based
   `error_string_matching` rule across all production library crates, forbidding `.contains`,
   `.starts_with`, `.ends_with`, `.strip_prefix`, `.strip_suffix`, `.split_once`, `.find`,
   `.eq_ignore_ascii_case`, and string-literal equality on destructured `Error` `message`/`reason`
   bindings or `<err>.to_string()`.

## Alternatives considered

- **Separate `Error::Sql { kind, message }` variant:** Keeps existing `InvalidQuery` call sites
  untouched, but splits query errors across two variants and makes callers match both. Putting
  `kind: QueryErrorKind` directly on `Error::InvalidQuery` keeps one unified variant and forces
  every new producer to choose a kind explicitly (or use `Error::invalid_query` for `Syntax`).

## Consequences

- Error prose can be improved freely without ever breaking SQLSTATE codes, `COMPACT` handling,
  timeout logging, or `COPY` desync reporting.
- `UndefinedFunction` (`42883`) now fires accurately for unknown scalar functions and invalid
  aggregate operand types (`SUM(text)` / `AVG(text)`).
- Any future error classification must add a variant or `*ErrorKind` member instead of inspecting
  formatted error text.

## Amendments

### 2026-12-30 — [ADR-0126](0126-compact-32-byte-error-layout-enum-generated.md)

Compacts `Error::QueryCancelled` to 32-byte `Error` layout, moves exhaustive `Error::sqlstate(&self)` onto `rizzdb_core::Error`, and bans classifier wildcards.
