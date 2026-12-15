# Issues

The work, one file per issue: `XXXX-<slug>.md`, referred to as `ISS-XXXX` everywhere. New issues
receive a random 4-character lowercase Crockford Base32 ID (`0-9`, `a-z` without `i/l/o/u`,
containing at least one letter) so parallel sessions do not collide; historical issues remain
4-digit sequential. The file starts as the issue's goal, becomes its spec while it
is worked on, and ends with its outcome. Which issues come next is decided by the active
[milestone](../milestones/README.md) (`scripts/records.py issue next`). Use `scripts/records.py`
(and the `records` skill) to list, create and check issues; never reuse an ID.

```markdown
---
id: ISS-0045
title: "The demo's block cache share"
status: planned            # planned | in-progress | done
priority: P1               # P0 (urgent, any milestone) | P1 | P2 | P3 (within the milestone); not needed once done
milestone: MS-0006         # optional: its milestone (docs/milestones/)
depends: [ISS-0044]        # issues that must be done first
split-from: ISS-0044       # optional: the issue it came out of
adrs: [ADR-0043]           # optional: decisions it makes or amends
created: 2026-12-03
closed: 2026-12-05         # once done
---

# ISS-0045 — The demo's block cache share

## Goal

What is wrong or missing now, with the figure or case that shows it, and what will be true when
the issue closes. For an engine change: the class of workloads that has the cost, stated
without the case that showed it (an engine change helps every user, not one measurement).

## Behavior

Written when the work starts, only if behaviour or public API changes: what the code does after
this issue, by public type or function; the rules, bounds and failure cases; what stays
unchanged.

## Tests

Each test by name and what it proves.

## Outcome

Written at close: delivered as specified or what differed; measurements with their protocol
(before and after); the gate the claim rests on (fast tier, full checks, hosted CI or "local
checks only"); the follow-up issues filed.
```

**P0: urgent, ahead of the milestone order.** A P0 issue is taken before the active milestone's
issues, whatever milestone it has or none, so an urgent issue need not be fitted into a
milestone it does not belong to. P0 is for a data-safety, liveness or resource-bound defect, a
defect of public API, and anything that blocks the work (a flaky per-push check). The defect
classes are defined by the threat model (ADR-0077): data safety is loss or corruption of
committed data, an isolation violation, or a wrong result without an error; liveness is a
server crash or a hang; a resource-bound defect is the process exceeding its hard memory cap or
a statement that cannot be cancelled within its bound. A statement from an authenticated user
that exhausts its own budget and ends with a proper error, or is cancelled within the bound, is
not P0 (file it as P1 or P2 by its cost to users). An agent may
file or raise an issue to P0 and names it in its next issue-close report; the user may lower
it. P0 issues are few: more than a handful is a question for the user, not a queue.

ISS-0001 to ISS-0044 were done before issue files existed: their outcome is the summary the
roadmap held, and their specs are the phase specs in [archive/phases/](../archive/phases/).
