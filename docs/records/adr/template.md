---
id: ADR-NNNN
title: "Title of the decision"
status: proposed           # proposed | accepted | superseded | deprecated
created: YYYY-MM-DD
issues: [IS-XXXX]          # the issues that make or amend it
# superseded-by: [ADR-NNNN]; superseded-in-part-by: [...]; amended-by: [...]; note: "..."
---

# ADR-NNNN — Title of the decision

- **Related:** ADR-NNNN, README invariant N

## Context

What problem forces a decision now? Which constraints, invariants and requirements apply?

## Decision

The decision, stated so that an implementer can follow it without further interpretation.

## Alternatives considered

- **Option A:** why not.
- **Option B:** why not.

## Consequences

What becomes easier, what becomes harder, what we must revisit and when.

## References

- Verified `refs/<repo>/<path>` pointers studied for this decision (or `n/a`).

## Amendments

Added after acceptance, never before: one dated entry per change (`### YYYY-MM-DD, IS-XXXX`),
saying what no longer holds and where the change is recorded; the front matter gets
`amended-by` or `superseded-in-part-by` when another ADR makes the change. Cite symbols, not
line numbers.
