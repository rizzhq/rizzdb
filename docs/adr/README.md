# Architecture Decision Records

One file per decision: `NNNN-<slug>.md`, referred to as `ADR-NNNN` across the codebase and
documentation. Keep ADRs concise (~30–60 lines) and reserve them for **foundational,
hard-to-reverse architectural decisions** where future engineers need to understand *why* a design
was chosen over rejected alternatives.

## When to write an ADR

Write a new ADR whenever a change meets any of these criteria:

1. **Overrides an accepted ADR:** modifies or replaces part of an existing `accepted` ADR's
   `## Decision` (must link `Amends:` or `Supersedes:` symmetrically).
2. **Hard-to-reverse contract or representation shift:** introduces or reshapes a durable, wire,
   API, or structural paradigm rather than extending an existing one incrementally *(for example,
   a new persisted IR/data model in the catalog, WAL, or indexes — not adding another field or SQL
   type to an existing format)*.
3. **System boundary, protocol, or invariant shift:** introduces or changes a cross-cutting
   boundary, concurrency/resource/execution protocol, or safety guarantee *(for example, locking or
   MVCC protocols, memory/I/O architecture, a new workspace crate, security/trust boundaries, or an
   audited `unsafe` escape hatch)*.
4. **Non-obvious design trade-off with a serious rejected alternative:** makes an architectural
   choice where a future engineer would reasonably ask *"why wasn't this done via X?"* *(for
   example, storage, execution, or wire-protocol trade-offs weighed against competing designs whose
   rationale would otherwise be lost)*.

Routine feature additions, bug fixes within an existing design, incremental format fields, and
internal refactors belong in [`docs/internals/`](../internals/README.md) rather than a new ADR.

## Where documentation lives

- **Foundational architectural decisions (*why*)** live here in `docs/adr/`: concise (~30–60 lines),
  immutable records of hard-to-reverse choices and the rejected alternatives behind them.
- **Current subsystem specifications (*how it works today*)** live in the living documents under
  [`docs/internals/`](../internals/README.md): on-disk and WAL format versions, SQL types, clauses,
  and built-ins, planner and index rules, memory/I/O mechanics, bounds, and parameter defaults.
- **User guides, demos, benchmarks, and internal tooling** live in
  [`docs/user/`](../user/README.md) or their respective directories (`demo/`, `scripts/`).

Numbers are permanent and remain stable when older ADRs are retired (gaps in the numbering sequence
are expected). Write ADRs as timeless architectural records stating technical constraints,
invariants, and tradeoffs directly, independent of project schedules or planning artifacts. Every
cross-reference to another ADR in Markdown documentation uses a clickable relative link
(`[ADR-NNNN](NNNN-<slug>.md)`).

## Metadata header

An ADR's state and lineage live in a Markdown bullet list directly below `# ADR-NNNN — <title>`,
using only these keys in exact canonical order:

1. `- **Status:**` `proposed` | `accepted` | `superseded`
2. `- **Created:**` `YYYY-MM-DD`
3. `- **Supersedes:**` `[ADR-XXXX](XXXX-<slug>.md), ...` *(optional; older ADRs replaced in full)*
4. `- **Superseded by:**` `[ADR-YYYY](YYYY-<slug>.md), ...` *(required iff `Status` is `superseded`)*
5. `- **Amends:**` `[ADR-XXXX](XXXX-<slug>.md), ...` *(optional; older ADRs modified in part)*
6. `- **Amended by:**` `[ADR-YYYY](YYYY-<slug>.md), ...` *(optional; newer ADRs modifying this ADR in part)*
7. `- **Related:**` `[ADR-ZZZZ](ZZZZ-<slug>.md), ...` *(optional; context links without lineage impact)*

All link lists (`Supersedes`, `Superseded by`, `Amends`, `Amended by`, `Related`) contain
comma-separated `[ADR-NNNN](NNNN-<slug>.md)` links sorted in ascending numerical order with no
free-form prose.

## Lifecycle & immutability

The body sections of an accepted ADR (`## Context`, `## Decision`, `## Alternatives considered`,
`## Consequences`) record the decision at the time it was made and are **never rewritten**. Living
details and current specifications live in [`docs/internals/`](../internals/README.md):

- **Routine evolution (preferred):** update the relevant living specification under
  [`docs/internals/`](../internals/README.md) without adding a new ADR or amending an existing ADR.
- **Full replacement (`Supersedes` / `Superseded by`):** reversing or replacing an older
  foundational decision as a whole gets a new ADR listing `- **Supersedes:** [ADR-XXXX](...)`. In
  the same commit, `ADR-XXXX` is updated to `- **Status:** superseded` with
  `- **Superseded by:** [ADR-YYYY](...)`. Production code, tests, scripts, and living docs outside
  `docs/adr/` never cite `superseded` ADRs — update comments to cite the active successor ADR or
  the relevant living specification instead.
- **Partial change by a new ADR (`Amends` / `Amended by`):** only when a new foundational ADR
  directly overrides part of an older ADR while the rest still stands. Add `- **Amends:**` on the
  new ADR, `- **Amended by:**` on the older ADR, and a brief `### YYYY-MM-DD — [ADR-YYYY](...)`
  pointer (`<= 5` non-empty lines) under `## Amendments` on the older ADR. Evolving subsystem
  details belong in [`docs/internals/`](../internals/README.md).

## Static enforcement

`cargo xtask check-disallowed` (`tools/xtask`) validates every file in `docs/adr/` and
`docs/internals/`:

- canonical header keys, ordering, statuses, dates, and ascending relative link lists;
- concise length budgets (`<= 80` lines for new ADRs, `<= 100` lines for historical ADRs, and
  `<= 450` lines per living specification under `docs/internals/`);
- clickable relative links for every source, script, config, and workflow path cited in
  `docs/internals/` (verified to exist on every push; links to `.rs` files whose label is a
  backtick Rust symbol also verify that the symbol is defined directly in that file);
- AST verification of qualified Rust symbol references (`Type::member`, `Type::{a, b}`,
  `mod::item`) in `docs/internals/` against the workspace `syn` symbol table;
- bidirectional graph symmetry (`Supersedes` ↔ `Superseded by`, `Amends` ↔ `Amended by`);
- cross-ADR-only `## Amendments` headings (`### YYYY-MM-DD — [ADR-NNNN](...)`, `<= 5` non-empty
  lines per entry) matching `Amended by` / `Superseded by` headers;
- zero dangling or `superseded` `ADR-NNNN` citations across code, tests, demo, scripts, and living
  documentation outside `docs/adr/`;
- CommonMark/GFM syntax validation (`pulldown-cmark`) across all repository Markdown files
  (unmatched backticks, unclosed fenced code blocks, unmatched `**`, unescaped raw `<tag>`
  placeholders, and GFM table column counts);
- zero milestone/phase/planning markers or raw ASCII control bytes.
