---
id: ISS-0039
title: "Index-attach catch-up bounded by work and time, committers slowed while it is behind"
status: done
depends: [ISS-0031]
---

# ISS-0039 — Index-attach catch-up bounded by work and time, committers slowed while it is behind

## Outcome

A handover's catch-up applies what its build left queued, then runs with committers slowed (the
priority gate held, up to 2 ms per commit) for at most `catch_up_slowdown` (200 ms) before the
attach takes what is left: a handover step is bounded by work and time, and an index attaches
under a load that outran the old rounds.

## Specs

Phases [69](../archive/phases/phase-69-catch-up-bound.md)
