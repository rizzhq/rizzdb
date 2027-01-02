# Architecture Decision Records

One file per decision (`NNNN-<slug>.md`, cited as `ADR-NNNN`). Reserve ADRs for **foundational,
hard-to-reverse architectural decisions** (~30–60 lines) where future engineers need to know *why* a
design was chosen over rejected alternatives. Current subsystem mechanics belong in
[`docs/internals/`](../internals/README.md); user guides live in [`docs/user/`](../user/README.md).

## When to write an ADR

Write a new ADR whenever a change meets any of these criteria:

1. **Overrides an accepted ADR:** modifies or replaces part of an existing `accepted` ADR's
   `## Decision` (must link `Amends:` or `Supersedes:` symmetrically).
2. **Hard-to-reverse contract or representation shift:** introduces or reshapes a durable, wire,
   API, or structural paradigm *(e.g. a new persisted IR/data model in catalog, WAL, or indexes —
   not adding another field or SQL type to an existing format)*.
3. **System boundary, protocol, or invariant shift:** changes a cross-cutting boundary,
   concurrency/resource/execution protocol, or safety guarantee *(e.g. locking/MVCC protocol,
   memory/I/O architecture, workspace crate, security/trust boundary, or audited `unsafe`)*.
4. **Non-obvious design trade-off with a serious rejected alternative:** makes an architectural
   choice where a future engineer would reasonably ask *"why wasn't this done via X?"*.

Routine feature additions, bug fixes within an existing design, incremental format fields, and
internal refactors belong in [`docs/internals/`](../internals/README.md). Numbers are permanent
(gaps from retired ADRs are expected); every ADR cross-reference in Markdown uses a clickable
relative link (`[ADR-NNNN](NNNN-<slug>.md)`).

## Metadata header

Place state and lineage in a Markdown bullet list directly below `# ADR-NNNN — <title>` in exact
canonical order (comma-separated `[ADR-NNNN](NNNN-<slug>.md)` links in ascending order, no prose):

1. `- **Status:**` `proposed` | `accepted` | `superseded`
2. `- **Created:**` `YYYY-MM-DD`
3. `- **Supersedes:**` `[ADR-XXXX](XXXX-<slug>.md), ...` *(optional; replaced in full)*
4. `- **Superseded by:**` `[ADR-YYYY](YYYY-<slug>.md), ...` *(required iff `Status` is `superseded`)*
5. `- **Amends:**` `[ADR-XXXX](XXXX-<slug>.md), ...` *(optional; modified in part)*
6. `- **Amended by:**` `[ADR-YYYY](YYYY-<slug>.md), ...` *(optional; newer ADR modifying in part)*
7. `- **Related:**` `[ADR-ZZZZ](ZZZZ-<slug>.md), ...` *(optional; context link without lineage)*

## Lifecycle & immutability

Accepted ADR bodies (`## Context`, `## Decision`, `## Alternatives considered`, `## Consequences`)
are **never rewritten**:

- **Routine evolution (preferred):** update [`docs/internals/`](../internals/README.md) directly.
- **Full replacement (`Supersedes` / `Superseded by`):** add a new ADR listing `- **Supersedes:**`,
  flip the older ADR to `Status: superseded` + `- **Superseded by:**`, and update any code, test,
  script, workflow, or living-doc citations to the active successor or living spec.
- **Partial override (`Amends` / `Amended by`):** link `- **Amends:**` / `- **Amended by:**`
  symmetrically and append a brief `### YYYY-MM-DD — [ADR-YYYY](...)` pointer (`<= 5` non-empty
  lines) under `## Amendments` on the older ADR.

## Static enforcement

`cargo xtask check-disallowed` (`tools/xtask`) enforces:

- canonical header keys, ordering, statuses, dates, and ascending relative link lists;
- length caps (`<= 80` lines new ADRs, `<= 100` historical ADRs, `<= 450` content lines per living
  spec in `docs/internals/`);
- AST verification of qualified Rust symbol references (`Type::member`, `Type::{a, b}`,
  `mod::item`) and backtick `.rs` link labels in `docs/internals/` against the workspace `syn`
  symbol table, plus broken relative-link validation across all Markdown docs;
- bidirectional `Supersedes` ↔ `Superseded by` and `Amends` ↔ `Amended by` symmetry and cross-ADR
  `## Amendments` caps (`<= 5` non-empty lines/entry);
- zero dangling or `superseded` `ADR-NNNN` citations across crates, tests, demo, scripts,
  workflows, and living docs outside `docs/adr/`;
- CommonMark structural checks (`pulldown-cmark`: unclosed fences, unmatched backticks, raw HTML
  tags), zero milestone/phase/planning markers, and zero raw ASCII control bytes.
