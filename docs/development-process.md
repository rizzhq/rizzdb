# Development Process

RizzDB is built by coding agents under delegation: write the code, test it, review what is
risky once, and tell the user what happened.

## Delegation and the user's checkpoints

An agent (the coordinator) plans, implements, reviews and closes issues without waiting for
the user. Once a milestone is active, implement all of its issues sequentially in one continuous
run without stopping between issues (close and push each issue, start `scripts/watch-ci.py` in the
background, and move straight to the next issue), stopping only for a fundamental blocker, a
checkpoint listed below, or final milestone closeout review.

**The agent stops and asks the user before:**

- spending above the plan's limits, a machine larger than the plan's measurement host, or
  deleting anything in the cloud project;
- changing or dropping a milestone exit criterion;
- deferring a data-safety, liveness or resource-bound defect (filing it below P0);
- changing a measurement protocol after its data has been seen.

**At each issue close** the coordinator sends the user a short report: the criteria with
verdicts, what was cut or missed, anything the user should know, and a 1-line
`Friction / suggestions:` line naming any entries added to the [suggestion box](suggestions.md)
(or `none`). **Suggestion-box triage** runs at each milestone close: the coordinator proposes a
disposition for each open entry (an issue, a process or tooling change, a merge, or a drop with its
reason), the user decides, and one commit applies them. **A milestone close waits for the user:** once all milestone issues are `done`, the coordinator
moves the milestone to `in-review` (`scripts/records.py milestone review MS-NNNN`) to run the
closeout gate (including a green full `nightly.yml` run on the milestone-closing commit) and
measure exit criteria by its protocol, writes `## Outcome` (with an explicit `MET` or `NOT MET`
verdict for every exit criterion — never softening an unmet criterion) and a brief
`## Retrospective` in the milestone file (what worked, friction & lessons learned,
DX/CI/monolith/ADR check, and recommendation: next feature milestone, 1–2 hygiene issues, or a
short cooldown), logs any unrecorded closeout/CI/test/tooling friction (retries, slow-test budget
notes, broken reproducers, timeouts) to [suggestions.md](suggestions.md), and then proposes triage
for all open suggestions. The user reviews and closes the milestone
(`scripts/records.py milestone close MS-NNNN`). Each new milestone is activated and started in a
fresh session so it begins with clean context.

## Documents

| Kind | Location | When |
| --- | --- | --- |
| Positioning | `docs/positioning.md` | Target market, deployment model, competitive landscape, differentiation, and evaluation agenda |
| Roadmap | `docs/roadmap.md` | The direction: the milestone now, the next ones, later ones. Changed when the user moves the work to another milestone |
| Milestone | `docs/milestones/NNNN-<slug>.md` | One goal for one area: its exit criteria and their protocol, then its outcome ([rules](milestones/README.md)) |
| Issue | `docs/issues/XXXX-<slug>.md` | One deliverable: its goal, then its behaviour and tests while it is worked on (the spec), then its outcome ([rules](issues/README.md)) |
| ADR | `docs/adr/NNNN-<slug>.md` | Any significant architectural, design, contract, or stack decision ([rules](adr/README.md)) |
| Testing guide | `docs/testing.md` | Test tiers, signal-vs-cost placement rules, warm/cold closeout time budgets, and fast-test guidelines |
| Suggestion box | `docs/suggestions.md` | Friction in the process, tooling, tests or instructions, and small code nits: one dated entry each (`scripts/records.py suggest`), triaged at milestone close. An engine defect or idea is an issue instead |
| Independent review | `docs/reviews/YYYY-MM-DD-<reviewer>.md` | Periodic fresh-agent project assessment; triaged once via an appended `## Triage` section (`scripts/records.py review list`, [rules](reviews/README.md)) |
| Archive | `docs/archive/` | Historical, not kept up to date: milestone plans and decision logs (P0–P4), phase specs and logs (Phases 0–71, `phases/`), experiment results, the storage RFC, past reviews |

Milestones, issues and ADRs are records of the same shape: one file each, named `<id>-<slug>.md`,
its state in a front matter, its heading `# <ID> — <title>`. `scripts/records.py` lists, filters,
creates and checks them (`scripts/records.py check` runs before every push); the `records` skill
(`.claude/skills/records/`) and `AGENTS.md` say how to work with them.

### Identifiers

Each kind of identifier has one form, used everywhere (prose, code comments, front matter):

| Kind | Form | Example |
| --- | --- | --- |
| Milestone | `MS-NNNN` (4-digit sequential) | `MS-0006` |
| Issue | `ISS-XXXX` (4 lowercase Crockford Base32 chars with ≥ 1 letter; legacy issues use 4 digits) | `ISS-0045` |
| Decision | `ADR-NNNN` (4-digit sequential) | `ADR-0034 decision 5` |
| Format and check rules | letter and number | `G7` |
| Phase (history, up to 2026-12-03) | `Phase N` | `Phase 40` |

New issues use random 4-character lowercase Crockford Base32 IDs (`0-9`, `a-z` without `i/l/o/u`,
with at least one letter) so parallel sessions never collide on issue IDs. Milestones and ADRs are
created rarely and keep 4-digit sequential IDs, checking `origin/main` before allocating the next
number.

A code comment says why the code is so and cites a decision (`ADR-NNNN`) or a rule, not the
issue or phase that wrote it: that history is in `git blame` and the commit's issue.
`cargo xtask check-disallowed` fails on any `Phase N` or `ISS-XXXX` reference in Rust under
`crates/` or `tests/`, on a reference to a record or phase that does not exist, and on the old
forms (an ADR number after a space, an issue as a hash and its number).

### Issue workflow

The next issue is the one in progress, else a P0 issue of any milestone or none, else the
highest priority (then oldest created, then lowest id) planned issue of the active milestone;
only one whose dependencies are done (`scripts/records.py issue next`). P0 is for urgent work
outside the milestone order: a data-safety, liveness or resource-bound defect, a public API defect,
a blocker of the work ([issues](issues/README.md)).

1. **When picking an issue:** `scripts/records.py issue start ISS-XXXX` (sets `status:
   in-progress`), committed with the first work, measurements and probes included: the status
   is how another session sees the issue is taken, and `records.py check` refuses a commit
   whose subject names a planned issue. If it changes behaviour or public
   API, add `## Behavior` and `## Tests` to its file (that is its spec, written before the code).
2. **When closing an issue** (in the closing commit): run closeout checks, pause to review the
   whole session (including verification) and log any unexpected friction, slowdown, workaround,
   ambiguity, or mismatch via `scripts/records.py suggest ISS-XXXX "..."`, write `## Outcome`
   (delivered as specified or what differed, measurements with their protocol, the gate the claim
   rests on), write or amend an ADR if a significant decision was made or changed, file each
   follow-up as a new issue (`scripts/records.py issue new`), update `README.md` if architecture,
   crates or public capabilities changed, run `scripts/records.py issue close ISS-XXXX` (sets
   `status: done` and `closed: <date>` and prints closeout reminders) and `scripts/records.py
   check`, and include `Friction / suggestions:` in the close report (`none` only if nothing
   caused friction or needed a workaround).

An issue is one deliverable with a checkable goal; a list of loosely related items is several
issues. Commits of an issue end their subject with its ID:
`A bulk fetch reads a group's chunks in one file read (ISS-0044)`.

### ADR lifecycle

Write a concise ADR (~30–60 lines, as in `ADR-0045`; `scripts/records.py adr new "Title" --issue
ISS-XXXX`, which defaults to `status: accepted` — pass `--proposed` for a draft) or a dated
amendment (`scripts/records.py adr amend ADR-NNNN --issue ISS-XXXX`) whenever a change makes or
alters a significant architectural, design, contract, or stack decision — anything that shapes
future work, crosses subsystem boundaries, commits to a persisted/wire/public contract, or
deliberately rejects a major alternative (for example: on-disk or wire formats, crate/subsystem
boundaries, public API or SQL/DDL semantics, concurrency/recovery/memory-budget mechanisms,
toolchain/stack choices, or deliberate non-choices). Skip ADRs for local optimizations within an
existing design, bug fixes, and UI polish.

The body of an accepted ADR is not rewritten. A reversed decision gets a new ADR
(`superseded-by` in the old one's front matter); anything smaller is a dated amendment in the
same commit as the change (`amended-by` when another ADR amends it). An ADR never promises what
the code does not do. `scripts/records.py check` refuses ADRs with unfilled template placeholders
and prints non-blocking notes when an active milestone has 0 open issues, an `in-review`
milestone awaits sign-off (or gained open issues), or a planned milestone has all issues done.

## Work

- **Implementation** by the coordinator or by subagents, with the cheapest model and effort
  that does the job. Briefs and reports are short.
- **Tests ([docs/testing.md](testing.md)):** new behaviour has a test; a defect's fix has a test in
  the same commit. Follow [docs/testing.md](testing.md) for tier placement (`unit`/`fast`/`suite`/
  `diff`/`slow`/`loom`), per-test budgets, and closeout time budgets (log budget drift via
  `scripts/records.py suggest`). Randomized tests print their seed (`RIZZDB_SEED` reproduces it).
  Timing tests use the simulated clock where they can. Add new integration tests as modules inside
  an existing grouped binary (`tests/fast/main.rs`, `tests/diff/main.rs`, `tests/slow/main.rs`, or
  `tests/suite/main.rs`) rather than creating new top-level `tests/*.rs` crates, unless the test
  needs its own `#[global_allocator]` or standalone release differential binary.
- **Review:** once per issue, by a fresh agent that has not seen the author's reasoning, and
  only over code that touches concurrency, durability or recovery. An issue without such code
  has no review.
- **Commits** go directly to `main`.

### Hardening & red-team loop

- **Sweep the whole class before patching:** when a P0 defect surfaces (e.g., an unchecked
  decoder allocation, an ambiguous sync path, or a typing/scoping bug), spend two minutes
  grepping all sibling paths in the same subsystem and fix the entire class in one commit,
  accompanied by a fast (< 1 s) permanent regression test covering both `Lsm` and `Column`
  storage where applicable.
- **Scoped blind Red-Team before milestone close:** on milestones that change storage,
  transactions, SQL semantics, or server/pgwire, run fresh read-only agents split across the
  affected domains (Storage/Durability, Txn/Concurrency/Indexes, SQL/Semantics, Server/pgwire)
  with no access to `docs/reviews/`, `docs/issues/`, `docs/milestones/`, or `git log`, asked to
  report only verifiable P0/P1 defects with a concrete trigger path. If a follow-up round is
  needed, **re-audit only domains that changed or had P0s** — skip domains that already passed
  cleanly and were untouched.
- **Rule of 3 (refactor instead of patching):** when P0 defects return to the same module or
  invariant three or more times across 1–2 milestones, stop point-patching and schedule a
  structural consolidation issue that enforces the invariant by construction (typed IR, shared
  state machine, or checked wrapper) rather than opt-in checks.

## Definition of done

- **Before every push** (fast local gate via `scripts/check-closeout.py --pre-push`): format,
  `clippy --workspace --all-targets`, cached `cargo xtask check-disallowed`,
  `scripts/records.py check`, and the `ci` profile excluding `rizzdb-bench`, as listed in
  `AGENTS.md`. Run `clippy --workspace --lib --bins` and `cargo doc --workspace --no-deps`
  locally too when changing public docs/API or `#[cfg(feature = "testing")]` (CI `fast` always
  checks them).
- **At issue close, once:** the full checks of `AGENTS.md` (`scripts/check-closeout.py` or
  `nightly.yml`), plus a crash campaign (`scripts/crash-campaign.py`) when touching durability
  or recovery.
- **At milestone close:** a green full `nightly.yml` run on the milestone-closing commit (covering
  `full`, `lsm-tiny`, `differentials`, `storage-column`, `fuzz-smoke`, `pg-drivers`, and
  `macos-smoke`) before closing the milestone (`scripts/records.py milestone close MS-NNNN`).
- **Say which gate a claim rests on:** the hosted run (short CI or full matrix) or "local
  checks only".
- No `unsafe` without an ADR. No new dependency without a note in the commit message.
- README and ADRs agree with the code.

## Measurements

- Only where an exit criterion is a measured figure.
- **An engine change must help every user, not the measurement.** A figure (the demo's, a
  benchmark's) shows where a cost is; the change removes that cost for the class of workloads
  that has it. Its spec names that class without the measured case, its tests include a case
  that is not the measured data, and it is on by default. Not allowed: a special case for one
  query, schema or dataset, a default tuned to one deployment, a flag only the measurement
  sets. A deployment's own settings (cache size, memory budget) belong to its configuration,
  not to the engine's defaults. A target only reachable otherwise is reported as missed.
- Targets and the protocol are fixed before the data; a missed target is reported, not moved.
- The engine is measured as it would be deployed (maintenance, preallocation and GC on).
- **Compare with a reference first.** When a performance question is about a workload a
  reference database is built for (a column scan, an aggregate, a point read, a cold first
  query), run the same data and query on it (DuckDB, SQLite, ClickHouse, RocksDB: the released
  package, sources in `refs/`) in the session's own environment before designing or discussing a
  fix. It takes minutes and says whether the engine is near, a few times off or far off, and
  which layout or algorithm to read in `refs/`. Its method and figures go into the issue. No
  approval is needed for it; a deployed check follows only when the decision depends on it.
- **The production demo is not a measurement host.** Experiments, comparisons and repeated
  fresh-instance measurements run on a service or VM of their own (the bench project,
  [bench-gcp.md](bench-gcp.md)); the production service is measured only for a milestone's
  final figures.

## Tooling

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
issue (`(ISS-XXXX)`) when it belongs to one. Living docs (`AGENTS.md`, process/testing/reference
guides, operational docs, READMEs) state current rules and behavior only — no dates,
decision-log provenance, or milestone/phase history; history belongs in ADRs, issues,
milestones, and `git log`.
