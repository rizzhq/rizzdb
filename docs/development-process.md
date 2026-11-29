# Development Process

NexDB is a prototype built by coding agents under delegation. The process is one fast mode:
write the code, test it, review what is risky once, and tell the user what happened. If
quality suffers, a rule is added here for the cause that was found; nothing is added in
advance.

Rewritten on 2026-11-29 (decision-log rows 128 and 129). The earlier, heavier process is in
the git history.

## Delegation and the user's checkpoints

An agent (the coordinator) plans, implements, reviews and closes phases without waiting for
the user.

**The agent stops and asks the user before:**

- spending above the plan's limits, a machine larger than the plan's measurement host, or
  deleting anything in the cloud project;
- changing or dropping a milestone exit criterion;
- deferring a data-safety, liveness or resource-bound defect to a later milestone;
- changing a measurement protocol after its data has been seen.

**At each phase close** the coordinator sends the user a short report: the criteria with
verdicts, what was cut or missed, anything the user should know. The next phase may start
meanwhile. **A milestone close waits for the user.**

## Documents

| Kind | Location | When |
| --- | --- | --- |
| Milestone plan | `docs/pN-plan.md` | Phases, scope, exit criteria |
| Phase spec | `docs/specs/` | Only for a phase that changes behaviour or public API: goal, criteria, interfaces, work items. Short. Ends with the outcome |
| Phase log | `docs/specs/logs/` | Optional: a few lines per work item when something is worth keeping |
| ADR | `docs/adr/` | A decision that would be painful to reverse |
| Decision log | `docs/p2-decision-log.md` | A scope cut, an accepted miss, or a decision of the user |
| Suggestion box | `docs/suggestions.md` | Friction that cost real time |

### ADR lifecycle

The body of an accepted ADR is not rewritten. A reversed decision gets a new ADR; anything
smaller is a dated amendment in the same commit as the change. An ADR never promises what
the code does not do.

## Work

- **Implementation** by the coordinator or by subagents, with the cheapest model and effort
  that does the job. Briefs and reports are short.
- **Tests:** new behaviour has a test; a defect's fix has a test in the same commit.
  Randomized tests print their seed (`NEXDB_SEED` reproduces it). Timing tests use the
  simulated clock where they can.
- **Review:** once per phase, by a fresh agent that has not seen the author's reasoning, and
  only over code that touches concurrency, durability or recovery. A phase without such code
  has no review.
- **Commits** go directly to `main`.

## Definition of done

- **Before every push** (a few minutes): format, both clippy lines,
  `scripts/check-disallowed.sh` and the `ci` profile of the suite, as listed in `AGENTS.md`.
- **At phase close, once:** the full checks of `AGENTS.md` and a crash campaign.
- **Say which gate a claim rests on.** While CI does not run, claims say "local checks only".
- No `unsafe` without an ADR. No new dependency without a note in the commit message.
- README and ADRs agree with the code.

## Measurements

- Only where an exit criterion is a measured figure.
- Targets and the protocol are fixed before the data; a missed target is reported, not moved.
- The engine is measured as it would be deployed (maintenance, preallocation and GC on).

## Conventions

Documents and commits are in English. Commit subjects follow the repository's style
(`type(scope): what changed`).
