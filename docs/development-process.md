# Development Process

How NexDB moves from a roadmap phase to reviewed code on `main`. Most implementation work is done
by coding agents, so we make the specs explicit enough to implement from without guessing,
and we review against those specs.

## Documents

| Kind | Location | Purpose | Lifetime |
| --- | --- | --- | --- |
| Roadmap / plan | `docs/prototype-plan.md` | Phases, scope, exit criteria | Updated at the end of each phase |
| Phase spec | `docs/specs/phase-N-<slug>.md` | Detailed design for one phase: interfaces, invariants, formats, test plan, work items | Draft → Approved → Implemented |
| ADR | `docs/adr/NNNN-<slug>.md` | One architectural decision with context, alternatives and consequences | Immutable once Accepted; replaced by a new ADR, never edited |
| RFC (later) | `docs/rfcs/NNNN-<slug>.md` | Cross-cutting designs spanning several phases (for example the storage-engine RFC) | Written when a design outgrows one phase spec |

Specs say *what we are building now*. ADRs say *why we chose it* and outlive the spec. If a
decision would be painful to reverse, or someone could reasonably ask "why did we do it this
way?" in six months, it gets an ADR. Local implementation choices stay in the spec or the code.

The P0 design decisions D1–D12 in the prototype plan are recorded as ADR 0001–0012 (status
`Proposed`). Each one is accepted in the design step of the phase that first depends on it.

## Review rounds

Everything that goes to human review (a spec, ADRs, or a work item's code) first goes through
**one agent review round**:

1. An independent review agent reviews it. "Independent" means a fresh agent that is given
   the artifact, the spec, the relevant ADRs and the README invariants, but not the author's
   reasoning or conclusions. For code, this is `/code-review` on the commit range. For specs
   and ADRs, it is a review agent asked to find gaps, contradictions with ADRs or invariants,
   ambiguities an implementer would have to guess at, and untestable exit criteria.
2. The author agent addresses every finding: it fixes the finding, or records why it does not
   (in the spec's `Review log`, or for ADRs reviewed on their own in
   `docs/adr/reviews/`).
3. Only then is the artifact handed to the human reviewer, with a short summary of what the
   agent round found and changed.

One round is the rule. A second agent round is run only if the fixes were substantial
(for example, a redesigned section or a new algorithm).

## Phase cycle

Every phase in `docs/prototype-plan.md` goes through the same four steps.

```text
1. Design ──► 2. Implement ──► 3. Review ──► 4. Close
   (human + agent)  (agent, per work item)  (agent + human)   (update plan)
      ▲                    │
      └── spec gap found ──┘
```

### 1. Design and clarification

- The agent drafts `docs/specs/phase-N-<slug>.md` from `docs/templates/phase-spec.md` and lists
  every open question explicitly.
- Before designing, the agent studies the relevant reference implementations listed in
  [references.md](references.md) and cites what it used in the spec.
- We resolve the questions together. Each resolved architectural question becomes an ADR or
  updates an existing `Proposed` ADR to `Accepted`.
- The spec ends with **work items**: review-sized slices (usually up to about 500 changed lines),
  each with acceptance criteria and the tests that prove them.
- When the draft is ready, it goes through an agent review round (see
  [Review rounds](#review-rounds)), then human review. Open questions found by either reviewer
  are added to the spec and resolved like the others.
- **Gate:** the spec has status `Approved`, has no open questions, and every ADR whose
  decisions the phase implements is `Accepted`. A spec may rely on individual rules of ADRs
  that are accepted in later phases; it quotes those rules, and if such an ADR changes, the
  spec is revisited. The approved spec is committed to `main` before implementation starts.

### 2. Implementation (agent)

All work is committed and pushed **directly to `main`**. There are no feature branches or PRs.
Review happens after the commits land (step 3).

- One work item at a time. Its commits carry the trailer `Work-Item: phase-N/<#>` so that the
  item's commit range can be found with `git log --grep`.
- Write the tests first for the item's acceptance criteria, then implement until they pass.
- Run the full definition-of-done checks **locally before every push**. `main` must stay
  green. If CI on `main` fails anyway, fixing it is the next commit, before anything else.
- The agent follows the spec and does not invent architecture. If the spec is wrong,
  ambiguous or incomplete, the agent stops and raises the question. It does not decide
  silently. Small clarifications go into the spec under `Implementation notes` in the same
  commit. Anything architectural goes back to step 1.
- When the item is done, the agent sets its status in the spec's work-item table to
  `Implemented` and records the commit range (`<first>..<last>`).

### 3. Review (commits on `main`)

Each work item is reviewed as its commit range on `main`, after it lands and before the next
work item starts.

- **Agent round first** (see [Review rounds](#review-rounds)): run `/code-review` on the
  item's commit range (at least `high`; use `ultra` for correctness-critical items such as WAL,
  recovery, MVCC visibility and compaction swap). The agent fixes the findings in follow-up
  commits with the same `Work-Item` trailer, then asks for human review.
- **Human review:** check the same range against the spec and invariants, not style.
  Comments go to the agent in the conversation (or as commit comments on GitHub), each
  referencing a file and line.
- **Review log:** every finding, automated or human, gets a row in the spec's `Review log`:
  source, finding, resolution (fixing commit or reason for not fixing). This replaces PR
  threads as the record of the review.
- **Done gate:** CI green on `main`, every review-log row resolved, acceptance criteria
  ticked. The agent sets the work item's status to `Reviewed`. The next work item starts only
  after that.
- Never rewrite history on `main` (no force-push, no amend of pushed commits). Fixes are
  always new commits.

### 4. Phase close

- Verify the phase **exit criteria** from the plan, including long-running randomized and
  crash tests.
- Set the spec status to `Implemented` and record what differed from the design.
- Tick the milestone in `README.md`. Update `docs/prototype-plan.md` if later phases are
  affected (scope, estimates, new risks).
- Write a short retro (a few bullets at the end of the spec) on what to change in this
  process.

## Definition of done (every push to `main`)

- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo nextest run` pass.
- New behavior is covered by tests. Randomized tests print their seed and are reproducible
  with `NEXDB_SEED`.
- **Load-sensitive tests** (a test that is new, replaced, or fixed after a failure, whose result
  depends on timing or machine load): it runs alone at least 200 times under synthetic load that
  saturates every core, in both the release and the debug build, plus at least 3 full workspace
  runs. A failure keeps its seed and state, and its cause is fixed (not hidden by a longer
  timeout). "N consecutive full workspace runs" is not used as a gate (P2 decision log row 54).
- Public items have doc comments stating which invariants they uphold (the README's
  "Non-negotiable invariants" are referenced by number, for example `// Invariant 2`).
- No `unsafe` without an ADR. No new dependency without a note in the commit message.
- Spec and ADRs are in sync with the code.

## Conventions

- Commits: Conventional Commits (`feat(log): …`, `fix(txn): …`, `docs(adr): …`).
- Documentation language: English. Discussion may happen in Czech.
- `AGENTS.md` at the repo root is the agent entry point: a short index of where things are.
  `CLAUDE.md` only imports it. Build and test commands are added to it in Phase 0.
