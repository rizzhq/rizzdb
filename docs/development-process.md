# Development Process

How NexDB moves from a plan to reviewed code on `main`. Implementation, review and most design
work are done by coding agents under delegation, so the process has to keep three things true
without a human reading every line: an independent check exists, the documents say what was
actually done, and the user decides what only the user can decide.

Revised on 2026-11-26 after the post-P2 reviews (P2 decision log rows 66–72). The section
[What P2 taught us](#what-p2-taught-us) lists what went wrong and which rule answers it.

## Prototype mode (in force from 2026-11-29)

Decided by the user on 2026-11-29 (decision-log row 128): NexDB is a prototype, and the
process below cost more than it found. P3 took two days; its reviews found almost nothing in
engine code, and most of the time went to proving that moves were moves, to one deep review
per work item, to a full gate per batch and to records of all three. **Where this section and
a later one disagree, this section holds.** The later sections stay as the heavier process to
return to when the code stops being a prototype.

| Topic | Rule |
| --- | --- |
| Spec | Short, for a phase that changes behaviour or public API. No review round. None for a mechanical phase |
| ADR | Only for a decision that would be painful to reverse. Amend by a dated note, as before |
| Review | One independent review per phase, by a fresh agent, over the code that touches concurrency, durability or recovery. Nothing else is reviewed. No review levels |
| Defect | The fix and its test in one commit. No recorded proof that the test failed before |
| Move or split | The compiler and the suite. `check-move.py` and `check-mir.sh` are optional |
| Before a push | Format, both clippy lines, `scripts/check-disallowed.sh`, the ci profile of the suite |
| Full checks | Once, at phase close, with a crash campaign. Not per work item or batch |
| Timing tests | Simulated clock where possible. The 200-run load rule only for a test that has flaked |
| Phase log | A few lines per work item: what exists, its tests, deviations |
| Decision log | A row only for a scope cut, an accepted miss, or something the user should know |
| Phase close | Criteria with verdicts in the spec (or the plan), and a short report to the user |
| Measurement | Only where a criterion is a measured figure. No before/after report for a refactoring |

Unchanged: the user's checkpoints (below), no deferral of a data-safety, liveness or
resource-bound defect without the user, a measurement protocol fixed before its data, direct
commits to `main`, and the suggestion box.

## Documents

| Kind | Location | Purpose | Lifetime |
| --- | --- | --- | --- |
| Milestone plan | `docs/pN-plan.md` | Phases, scope, exit criteria | Updated at the end of each phase |
| Phase spec | `docs/specs/phase-N-<slug>.md` | The design contract of one phase | Draft → Approved → Implemented |
| Phase log | `docs/specs/logs/phase-N-log.md` | Implementation notes, review log, measurements in progress | Appended during the phase |
| ADR | `docs/adr/NNNN-<slug>.md` | One architectural decision with context, alternatives and consequences | See [ADR lifecycle](#adr-lifecycle) |
| Decision log | `docs/p2-decision-log.md` (continued for P3 and later, rows numbered through) | Every decision taken under delegation, one row each | Appended |
| Suggestion box | `docs/suggestions.md` | Friction and improvement ideas noticed by agents | Appended; triaged at phase close |

Specs say *what we are building now*. ADRs say *why we chose it* and outlive the spec. If a
decision would be painful to reverse, or someone could reasonably ask "why did we do it this
way?" in six months, it gets an ADR. Local implementation choices stay in the spec or the code.

### Spec size

A spec is a contract a reviewer can read in one sitting: goal and exit criteria, interfaces,
formats, invariants, the failure matrix, gates and work items. It does not prescribe internal
function decomposition, and it does not hold a diary.

- **About 600 lines at most.** A spec that needs more is two phases.
- **Implementation notes and the review log go to the phase log,** not the spec. The spec changes
  after approval only where the contract changes, and such a change is a decision-log row.
- **Outcome and retro** are a short closing section of the spec (what differed from the design,
  what to change in this process), written at phase close.

### ADR lifecycle

- Statuses: `Proposed` → `Accepted` → (`Superseded by NNNN` | `Deprecated`).
- **The body of an accepted ADR is not rewritten.** A reversed decision gets a new ADR and the
  old one is marked `Superseded by NNNN`.
- **Anything smaller is an amendment:** a dated entry in the ADR's `Amendments` section saying
  what changed and where it is recorded, plus a line in the header (`Amended:` or `Superseded in
  part by:`) so a reader sees it before the body. The index in `docs/adr/README.md` carries the
  same note.
- **A cut is an amendment.** When a phase cuts or defers something an accepted ADR decides, the
  ADR is amended in the same commit as the cut. An ADR never promises what the code does not do.
- ADRs cite symbols (types, functions, constants), not line numbers.

## Delegation and the user's checkpoints

All phases are delegated: an agent (the coordinator) drafts specs, has them reviewed, implements,
reviews and closes without waiting for the user. Under delegation the coordinator approves specs
and accepts ADRs by its own judgment and records each such decision in the decision log.

**The agent stops and asks the user before:**

- a machine larger than the plan's measurement host, spending above the plan's limits, or
  deleting anything in the cloud project;
- narrowing, replacing by a proxy, restating or dropping a **milestone exit criterion**;
- deferring a liveness, data-safety or resource-bound defect to a later milestone;
- skipping a review this document requires;
- changing a protocol after its data has been seen.

**The phase-close report** is the user's checkpoint. At each phase close the coordinator sends
the user one short report and the user reads it after the fact; the next phase may start
meanwhile. It lists, with links:

- the exit criteria and how each was verified, and by which gate (CI run, or local only);
- the ADRs accepted or amended in the phase;
- every decision-log row of the phase that cut scope or accepted a miss;
- the open suggestion-box entries.

**A milestone close** waits for the user: the criteria verdicts and the next milestone's exit
criteria are the user's to accept.

## Roles and independence

The author of an artifact does not review it, and the reviewer does not see the author's
reasoning.

- **Specs and ADRs** are drafted and reviewed by the strongest model available.
- **Implementation** may use a cheaper model, working from the approved spec.
- **Code review** is done by a fresh agent, given the commit range, the spec, the relevant ADRs
  and the README invariants but not the author's reasoning. It may run on the same model as the
  author (P2 decision log row 73).
- **Milestone reviews** are run by several independent reviewers that do not read each other's
  reports (`docs/reviews/`).

## Review rounds

Every spec, ADR and work item goes through an agent review round before it counts as approved or
reviewed:

1. An independent review agent reviews it (see [Roles](#roles-and-independence)). For code this
   is `/code-review` on the commit range. For specs and ADRs the reviewer looks for gaps,
   contradictions with ADRs or invariants, ambiguities an implementer would have to guess at,
   and untestable exit criteria.
2. The author addresses every finding: it fixes it, or records why not, in the phase log's
   review log (for ADRs reviewed on their own, in `docs/adr/reviews/`).

- **Specs: at most two rounds.** A spec that still has blocking design findings after the second
  round is split, or the open part becomes a spike with its own small spec.
- **Code: reviewed in batches** of two to four related work items (about 1 000–1 500 production
  lines), which catches interactions that single-item reviews miss. At least `high`; `ultra` for
  WAL, recovery, MVCC visibility, compaction swap and on-disk format trust boundaries.
- **No silent skip.** Every commit range that touches `crates/` has a review-log entry before the
  phase closes. Skipping a required review is a stop-and-ask.

## Phase cycle

```text
1. Design ──► 2. Implement ──► 3. Review ──► 4. Close
      ▲                │
      └── spec gap ────┘
```

### 1. Design

- The agent drafts `docs/specs/phase-N-<slug>.md` from `docs/templates/phase-spec.md` and lists
  every open question.
- Before designing, the agent studies the relevant reference implementations in `refs/`
  ([references.md](references.md)) and cites the files it read. A reference that is not in
  `refs/` is fetched first; nothing is cited from memory.
- **Estimates:** work items are sized in production lines, with tests estimated separately. P2's
  phases landed at two to four times their estimates, so a phase whose estimate exceeds about
  3 000 production lines is split before it starts.
- **Cut rules** are written into the spec before implementation: what is cut, in which order,
  at which checkpoint. They count production lines only, never tests, and a cut follows the ADR
  rule above.
- **Gate:** the spec is `Approved` (by the coordinator under delegation), has no open questions,
  every ADR the phase implements is `Accepted`, and the approved spec is committed to `main`
  before implementation starts.

### 2. Implementation

All work is committed and pushed **directly to `main`**. There are no feature branches or PRs.

- One work item at a time. Its commits carry the trailer `Work-Item: phase-N/<#>`. A commit is
  about 500 changed lines or fewer; a larger one is split unless it is a pure move.
- Tests first for the item's acceptance criteria, then the implementation.
- The **per-push checks** run locally before every push (see
  [Definition of done](#definition-of-done)).
- The agent follows the spec and does not invent architecture. A wrong, ambiguous or incomplete
  spec is fixed in the spec (a contract change, logged) or goes back to step 1.
- Friction with the process, the tooling or the codebase goes into `docs/suggestions.md` as it
  is noticed, one dated line.

### 3. Review

- The agent review round runs on the batch's commit range; fixes are follow-up commits with the
  same trailer. Never rewrite history on `main`.
- **Done gate for a work item:** the full checks pass, every review-log row is resolved, the
  acceptance criteria are ticked. The item's status becomes `Reviewed`.

### 4. Phase close

- Verify the phase's exit criteria, including the long randomized and crash tests, and run the
  **full CI matrix** (started by hand) on the closing commit.
- Set the spec to `Implemented`, write the outcome and the retro. The retro answers, at least:
  did CI run; did any required review not happen; how far off were the estimates; what is in the
  suggestion box.
- Update the plan, the README's status and any ADR the phase amended.
- Send the phase-close report.

## Definition of done

Two tiers. The commands are in `AGENTS.md`.

- **Per push:** format, clippy (all targets, and the libraries and binaries alone, which build
  no dev-dependency and so no `testing` feature), the lint script and the fast test profile
  (`ci`), a few minutes. CI runs the same on every code push.
- **Full, at a work item's done gate and at phase close:** the whole suite in the default,
  tiny-LSM and column-primary configurations, doctests, loom (warning-free), clippy on the
  release profile, warning-free docs without features and with all features, and the
  measurement build of the bench (`scripts/check-bench-plain.sh`), and a compile check of
  `nexdb-log`, `nexdb-lsm`, `nexdb-txn` and `nexdb-model` each alone (`cargo check -p <crate>
  --all-targets`; a single-crate test build mixes feature settings that no workspace build
  has; warnings are accepted there). In CI this is the
  hand-started matrix.
- **When `scripts/` changes:** the script lint (`scripts/check-scripts.sh`); in CI its own
  workflow (P2 decision log row 79).

And always:

- **Say which gate a claim rests on.** "Definition of done passed" means CI ran it. If CI did not
  run (no minutes, an outage), the documents say "local checks only" and the phase-close report
  repeats it. A gate that cannot be enforced is reported, not assumed.
- New behavior is covered by tests. Randomized tests print their seed and are reproducible with
  `NEXDB_SEED`. A test that takes 10 s or more is added to the `ci` profile's exclusion list.
- **Load-sensitive tests** (new, replaced, or fixed after a failure, with a result that depends
  on timing or machine load): the test runs alone at least 200 times under synthetic load that
  saturates every core, in both the release and the debug build, plus at least 3 full workspace
  runs. A failure keeps its seed and state, and its cause is fixed, not hidden by a longer
  timeout. "N consecutive full workspace runs" is not used as a gate (P2 decision log row 54).
- Public items have doc comments stating which invariants they uphold (by the README's number).
- No `unsafe` without an ADR. No new dependency without a note in the commit message.
- Spec, ADRs and README are in sync with the code.

## Measurements

- **Targets before data.** Target rules are fixed in the spec before the runs, and a missed gate
  is recorded and carried, never moved.
- **Measure the engine as it would be deployed:** background executor, WAL preallocation and GC
  on, long enough to reach a steady state. A run in another configuration is labelled as such.
- **Report more than the gate:** the queries and percentiles outside the gate (for example Q1,
  p99.9, the competitor at its default thread count) are reported beside it, so a gate met by a
  narrow change is visible as narrow.
- **Performance gates at milestone close only.** Within a phase, performance is reported against
  the standing comparison table (PostgreSQL, SQLite, DuckDB); correctness and durability gates
  apply everywhere.
- Raw output stays in the bench bucket; the repository gets the results document and a run
  manifest. Results are compared by a script that fails on inequality, not by eye.

## Conventions

- Commits: Conventional Commits (`feat(log): …`, `fix(txn): …`, `docs(adr): …`).
- Documentation language: English. Discussion may happen in Czech.
- `AGENTS.md` at the repo root is the agent entry point: a short index and the commands.
  `CLAUDE.md` only imports it.

## What P2 taught us

| What happened in P2 | Rule that answers it |
| --- | --- |
| CI ran no job for the whole milestone and no document said so | Say which gate a claim rests on; a short CI that fits the free minutes; the full matrix at phase close |
| Author, reviewer and approver were the same model, and the document still described a human gate | Roles and independence; delegation written down with stop rules and a phase-close report |
| Specs grew to 2 400–4 000 lines and took three or four review rounds | Spec size; phase log; at most two rounds |
| A required `ultra` review was skipped without a record | No silent skip; skipping is a stop-and-ask |
| Line-count cut rules counted tests, so thorough tests cut features (RLE, hard-link export) | Cut rules count production lines only |
| Cuts left accepted ADRs promising things the code does not do (0038, 0039) | A cut is an amendment, in the same commit |
| Phases landed at two to four times their estimates | Estimates in production lines; split above about 3 000 |
| Exit criteria were narrowed or replaced by proxies under delegation | Stop-and-ask on any change to a milestone exit criterion |
| The headline benchmark ran without executor, GC or checkpoints | Measure the engine as deployed |
| A criterion was closed by a change shaped to one query | Report more than the gate |
| References were cited from memory because `refs/` was absent | `refs/` fetched by the environment; nothing cited from memory |
| Retros discussed measurement mechanics and missed the structural problems | Retro questions; the suggestion box |
| 8.8 MB of raw benchmark output in git | Raw output stays in the bucket |
