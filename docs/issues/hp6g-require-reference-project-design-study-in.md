---
id: ISS-hp6g
title: "Require reference-project design study in development-process.md and AGENTS.md"
status: done
priority: P2
depends: []
created: 2026-12-23
closed: 2026-12-23
---

# ISS-hp6g — Require reference-project design study in development-process.md and AGENTS.md

## Goal

Codify in `docs/development-process.md` and `AGENTS.md` that before designing any architectural change, rewrite, new subsystem, or non-trivial implementation, agents must study relevant reference projects in `refs/` (`docs/references.md`, `./scripts/fetch-refs.py`) for proven architecture, invariants, and failure modes — and propose adding a suitable open-source reference project if the domain is not yet covered — rather than mentioning reference DBs only for performance measurements.

## Outcome

- Added a **Reference-first design** rule at the top of `## Work` in [`docs/development-process.md`](../development-process.md) and under `Guardrails` in [`AGENTS.md`](../../AGENTS.md), requiring agents to study `refs/` (`docs/references.md`) before non-trivial implementation or architectural design, propose adding missing domain references when needed, and verify any `refs/` citations in issue specs or ADRs (study, don't copy).

