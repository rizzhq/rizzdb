# Architecture Decision Records

One file per decision: `NNNN-<slug>.md`, referred to as `ADR-NNNN` across the codebase and
documentation. Keep new ADRs concise (~30–60 lines) and scoped strictly to lasting **engine**
decisions: storage and wire formats, transaction/MVCC semantics, SQL/planner/executor contracts,
server runtime and security boundaries, and workspace crate boundaries. Demos, web UI, benchmarks,
and internal tooling do not belong here, and routine extensions within an established rule (adding
another built-in function, SQL type, or ordinary crate dependency edge) update code and
[`docs/internals/architecture.md`](../internals/architecture.md) without ADR churn.

Numbers are permanent and never reused or renumbered when an older ADR is retired. Write ADRs as
timeless architectural records: state technical constraints, formats, and invariants directly, and
never frame titles, filenames, or prose around project milestones (`P0`, `M1`, "first milestone"),
planning phases, roadmaps, epics, tasks, or decision logs. Every cross-reference to another ADR in
Markdown documentation uses a clickable relative link (`[ADR-NNNN](NNNN-<slug>.md)`).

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
`## Consequences`) record the decision at the time it was made and are **never rewritten**
([`docs/internals/architecture.md`](../internals/architecture.md) holds the living whole-system
overview):

- **Full replacement (`Supersedes` / `Superseded by`):** reversing or replacing an older decision
  as a whole gets a new ADR listing `- **Supersedes:** [ADR-XXXX](...)`. In the same commit,
  `ADR-XXXX` is updated to `- **Status:** superseded` with `- **Superseded by:** [ADR-YYYY](...)`.
  Production code, tests, scripts, and living docs outside `docs/adr/` never cite `superseded`
  ADRs — update comments to cite the active successor ADR instead.
- **Partial change by a new ADR (`Amends` / `Amended by`):** when a new architectural decision
  replaces or cuts part of an older ADR while the rest of the older ADR still stands, the new ADR
  lists `- **Amends:** [ADR-XXXX](...)`, and `ADR-XXXX` keeps `- **Status:** accepted`, adds
  `[ADR-YYYY](...)` to `- **Amended by:**`, and appends a brief `### YYYY-MM-DD — [ADR-YYYY](...)`
  entry under `## Amendments` stating which part of `## Decision` no longer holds and what
  replaced it.
- **In-place refinement (`## Amendments`):** minor parameter, bound, or edge-case refinements to an
  existing decision that do not warrant a new ADR are appended as `### YYYY-MM-DD` entries under
  `## Amendments` at the end of the file.

## Static enforcement

`cargo xtask check-disallowed` (`tools/xtask`) validates every file in `docs/adr/`:

- canonical header keys, ordering, statuses, dates, and ascending relative link lists;
- bidirectional graph symmetry (`Supersedes` ↔ `Superseded by`, `Amends` ↔ `Amended by`);
- consistency between `## Amendments` citations and `Amended by` / `Superseded by` headers;
- zero dangling or `superseded` `ADR-NNNN` citations across code, tests, demo, scripts, and living
  documentation outside `docs/adr/`.

*(Historical note: where an older ADR body mentions `scripts/check-disallowed.sh`,
`scripts/check_foundation_names.py`, or `scripts/check_index_gates.py`, those rules now run inside
`cargo xtask check-disallowed` over Rust tokens.)*
