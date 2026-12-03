# Development Process

RizzDB is built by coding agents under delegation: write the code, test it, review what is
risky once, and tell the user what happened.

## Delegation and the user's checkpoints

An agent (the coordinator) plans, implements, reviews and closes issues without waiting for
the user.

**The agent stops and asks the user before:**

- spending above the plan's limits, a machine larger than the plan's measurement host, or
  deleting anything in the cloud project;
- changing or dropping a milestone exit criterion;
- deferring a data-safety, liveness or resource-bound defect to a later milestone;
- changing a measurement protocol after its data has been seen.

**At each issue close** the coordinator sends the user a short report: the criteria with
verdicts, what was cut or missed, anything the user should know. The next issue may start
meanwhile. **A milestone close waits for the user.**

## Documents

| Kind | Location | When |
| --- | --- | --- |
| Roadmap (issue tracker) | `docs/roadmap.md` | Issues `#N` (one deliverable each), `Priority` (`P1`/`P2`/`P3`), status (`Planned`/`In progress`/`Done`), links to specs |
| Issue spec | `docs/specs/issue-N-<slug>.md` | Only for an issue that changes behaviour or public API: goal, behaviour, tests. Short. Ends with the outcome ([template](templates/issue-spec.md)) |
| ADR | `docs/adr/` | A decision that would be painful to reverse |
| Suggestion box | `docs/suggestions.md` | Friction that cost real time |
| Archive | `docs/archive/` | Historical, not kept up to date: milestone plans and decision logs (P0–P4), phase specs and logs (Phases 0–71, `phases/`), experiment results, the storage RFC, past reviews |

### Identifiers

Each kind of identifier has one form, so a reference says what it points to:

| Kind | Form | Example |
| --- | --- | --- |
| Issue | `#N` | `#45` |
| Decision | `ADR NNNN` | `ADR 0034 decision 5` |
| Format and check rules | letter and number | `G7` |
| Phase (history, up to 2026-12-03) | `Phase N` | `Phase 40` |

A code comment says why the code is so and cites a decision (`ADR NNNN`) or a rule, not the
issue or phase that wrote it: that history is in `git blame` and the commit's issue. Existing
`Phase N` references stay; `cargo xtask check-disallowed` fails on a new one in `crates/` or
`tests/` and on a reference to an ADR, issue or phase that does not exist.

### Issue workflow

Keep the roadmap current in two small steps so no extra tracking files are needed:

1. **When picking an issue:** set its status in `docs/roadmap.md` to `In progress`; if it
   changes behaviour or public API, create `docs/specs/issue-N-<slug>.md`.
2. **When closing an issue** (in the same commit or closing commit):
   - mark the spec `Closed (YYYY-MM-DD; <gate>)` with an `## Outcome`;
   - mark the issue `Done` (priority `—`) in `docs/roadmap.md` with its spec link, and file each
     follow-up as a new issue (the next free `#N`, `Planned`) with its own priority;
   - update `README.md` if architecture, crates, or public capabilities changed.

An issue is one deliverable with a checkable goal; a list of loosely related items is several
issues. Commits of an issue end their subject with its number:
`A bulk fetch reads a group's chunks in one file read (#44)`.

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
- **Review:** once per issue, by a fresh agent that has not seen the author's reasoning, and
  only over code that touches concurrency, durability or recovery. An issue without such code
  has no review.
- **Commits** go directly to `main`.

## Definition of done

- **Before every push** (a few minutes): format, both clippy lines,
  `cargo xtask check-disallowed` and the `ci` profile of the suite, as listed in `AGENTS.md`.
- **At issue close, once:** the full checks of `AGENTS.md` and a crash campaign.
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

Documents and commits are in English. A commit subject says what changed and ends with its
issue (`(#N)`) when it belongs to one.
