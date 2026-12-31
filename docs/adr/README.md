# Architecture Decision Records

One file per decision: `NNNN-<slug>.md`, referred to as `ADR-NNNN` across the codebase and
documentation. Keep new ADRs concise (~30–60 lines) and scoped strictly to lasting **engine**
decisions: storage and wire formats, transaction/MVCC semantics, SQL/planner/executor contracts,
server runtime and security boundaries, and workspace crate boundaries. Demos, web UI, benchmarks,
and internal tooling do not belong here.

An ADR's state is recorded in a metadata list directly below its `# ADR-NNNN — <title>` heading:

- `- **Status:**` `proposed` | `accepted` | `superseded` | `deprecated`
- `- **Created:**` `YYYY-MM-DD`
- Optional lineage fields (clickable relative links): `- **Superseded by:**`,
  `- **Superseded in part by:**`, `- **Amended by:**`, `- **Note:**`

Numbers are permanent and never reused or renumbered when an older ADR is retired. References to
other ADRs in Markdown documentation are written as clickable relative links
(`[ADR-NNNN](NNNN-<slug>.md)`).

The body of an accepted ADR is never rewritten: a reversed decision gets a new ADR and the old one
is marked `superseded`; smaller changes or refinements are appended as dated entries (`### YYYY-MM-DD`)
under `## Amendments` in the same commit as the change.

**Superseded in part** means a decision of an ADR was replaced or cut while the rest stands.

**Lint tooling:** where an older ADR says a rule is enforced by `scripts/check-disallowed.sh`,
`scripts/check_foundation_names.py`, or `scripts/check_index_gates.py`, the rule is enforced by
`cargo xtask check-disallowed` (`tools/xtask`), which reads Rust tokens instead of raw lines.
