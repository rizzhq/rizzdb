# Phase N — Title

<!-- At most about 600 lines: the contract, not the diary. See docs/development-process.md. -->

- **Status:** Draft | Approved | Implemented
- **Log:** `docs/archive/phases/logs/phase-N-log.md` (implementation notes and the review log live there)
- **Plan section:** `docs/pN-plan.md#phase-n--…`
- **ADRs:** NNNN, NNNN

## Goal and exit criteria

Copied from the plan and refined into checkable statements.

## Scope

In and out of scope for this phase.

## Design

### Types and interfaces

Rust signatures for public types and traits, with the invariants each upholds.

### Data formats

On-disk and in-memory layouts, versioning, checksums (if any).

### Algorithms and state machines

Step-by-step behavior, including failure and crash points.

### Concurrency

What runs concurrently, which locks or orderings protect what, and which publication points
apply.

## Test plan

Unit, property, differential and crash tests, and which exit criterion each one proves.

## Open questions

Numbered. Must be empty before the status becomes `Approved`.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer `Work-Item: phase-N/<#>`.

| # | Item | Acceptance criteria | Est. prod / test lines | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | | | | | Pending | |

## Cut rules

What is cut, in which order and at which checkpoint, if the phase runs over. Production lines
only; a cut that changes an accepted ADR amends it in the same commit.

## Outcome and retro

Filled in at phase close: what differed from the design; whether CI ran; whether every required
review happened; estimates against actuals; what the suggestion box holds.
