# Development Process

RizzDB is built by coding agents under delegation: write the code, test it, review what is
risky once, and tell the user what happened.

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
| Roadmap | `docs/roadmap.md` | Living backlog after P3: sequential `#N` IDs, `Priority` (`P1`/`P2`/`P3`), status (`Planned`/`In progress`/`Done`), links to phase specs |
| Milestone plans | `docs/archive/pN-plan.md` | Historical (P0–P4); phases, scope, exit criteria |
| Phase spec | `docs/specs/` | Only for a phase that changes behaviour or public API: goal, criteria, interfaces, work items. Short. Ends with the outcome |
| Phase log | `docs/specs/logs/` | Optional: a few lines per work item when something is worth keeping |
| ADR | `docs/adr/` | A decision that would be painful to reverse |
| Decision log | `docs/decision-log.md` | A scope cut, an accepted miss, or a decision of the user (P0–P3 archived in `docs/archive/`) |
| Suggestion box | `docs/suggestions.md` | Friction that cost real time |

### Roadmap workflow

Keep the roadmap current in two small steps so no extra tracking files are needed:

1. **When picking a phase:** set the item's status in `docs/roadmap.md` to `In progress` and
   create `docs/specs/phase-NN-<slug>.md` citing its `#N` ID.
2. **When closing a phase** (in the same commit or closing commit):
   - mark `docs/specs/phase-NN-<slug>.md` as `Closed (YYYY-MM-DD; <gate>)` with an `## Outcome`;
   - mark the item `Done` (priority `—`) in `docs/roadmap.md`, link the spec, and split any
     remaining follow-up into a new sequential `#N` (`Planned`) with its own priority;
   - update `README.md` if architecture, crates, or public capabilities changed.

### ADR lifecycle

The body of an accepted ADR is not rewritten. A reversed decision gets a new ADR; anything
smaller is a dated amendment in the same commit as the change. An ADR never promises what
the code does not do.

## Work

- **Implementation** by the coordinator or by subagents, with the cheapest model and effort
  that does the job. Briefs and reports are short.
- **Tests:** new behaviour has a test; a defect's fix has a test in the same commit.
  Randomized tests print their seed (`RIZZDB_SEED` reproduces it). Timing tests use the
  simulated clock where they can.
- **Review:** once per phase, by a fresh agent that has not seen the author's reasoning, and
  only over code that touches concurrency, durability or recovery. A phase without such code
  has no review.
- **Commits** go directly to `main`.

## Definition of done

- **Before every push** (a few minutes): format, both clippy lines,
  `cargo xtask check-disallowed` and the `ci` profile of the suite, as listed in `AGENTS.md`.
- **At phase close, once:** the full checks of `AGENTS.md` and a crash campaign.
- **Say which gate a claim rests on:** the hosted run (short CI or full matrix) or "local
  checks only".
- No `unsafe` without an ADR. No new dependency without a note in the commit message.
- README and ADRs agree with the code.

## Measurements

- Only where an exit criterion is a measured figure.
- Targets and the protocol are fixed before the data; a missed target is reported, not moved.
- The engine is measured as it would be deployed (maintenance, preallocation and GC on).

## Tooling

Decided on 2026-11-30 (decision log row 136), after lints written in bash and awk were evaded
twice and one refused to run at a milestone close.

- **No new shell scripts, and no awk, sed or grep over source code.** `scripts/check-scripts.py`
  fails on a tracked `*.sh` file that is not a listed entry shim.
- **A check that reads Rust sources is Rust:** a rule in `tools/xtask`, over tokens
  (`cargo xtask ...`), with a fixture whose marked lines it must report exactly and a unit test.
- **Everything else is Python:** standard library only, a unit test under `scripts/tests/` for
  its logic, external commands through `subprocess` with their exit status checked.
- **Shell only as an entry shim:** when something outside the repository executes a path, that
  file starts the real program and does nothing else (at most 40 lines). One older exception
  is listed beside the shim in `scripts/check-scripts.py`: the permission hook under
  `.claude/hooks/`, which an agent does not rewrite on its own.
- **Before adding a tool or a rule, ask whether it is needed.** A check nobody would miss is
  deleted, not ported.

## Conventions

Documents and commits are in English. Commit subjects follow the repository's style
(`type(scope): what changed`).
