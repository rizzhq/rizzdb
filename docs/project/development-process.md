# Development Process

RizzDB is built by coding agents under delegation: write the code, test it, review what is
risky once, and tell the user what happened.

## Delegation and the user's checkpoints

An agent (the coordinator) plans, implements, reviews and closes issues without waiting for
the user. Once a milestone is active, implement all of its issues sequentially in one continuous
run without stopping between issues (close and push each issue, start [`scripts/watch-ci.py`](../../scripts/watch-ci.py) in the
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
closeout gate (including a green full [`nightly.yml`](../../.github/workflows/nightly.yml) run on the milestone-closing commit) and
measure exit criteria by its protocol, writes `## Outcome` (with an explicit `MET` or `NOT MET`
verdict for every exit criterion — never softening an unmet criterion) and a brief `## Retrospective` in the milestone file (what worked, friction & lessons learned,
`cargo xtask health` before → after structural delta, DX/CI/monolith/ADR check, and recommendation:
next readiness/hardening milestone, 1–2 hygiene issues, or next feature milestone once core
readiness is met), updates [`docs/project/readiness-rubric.md`](readiness-rubric.md) with current
`cargo xtask health` metrics and re-evaluated BARS scores for touched subsystems, logs any
unrecorded closeout/CI/test/tooling friction (retries, slow-test budget notes, broken reproducers,
timeouts) to the [suggestion box](suggestions.md), and then proposes triage for all open
suggestions. The user reviews and closes the milestone (`scripts/records.py milestone close MS-NNNN`). Each new milestone is activated and started in a fresh session so it begins with clean context.

## Documents

| Kind | Location | When |
| --- | --- | --- |
| Docs index | [`docs/README.md`](../README.md) | Audience-based index across product evaluation, application usage, engine internals, and process |
| User guide | [`docs/user-guide.md`](../user/README.md) | Running `rizzdb-server`, client/ORM setup, storage/index/search/JSON recipes, and embedded Rust API |
| Positioning | [`docs/positioning.md`](../user/concepts.md) | Target market, deployment model, competitive landscape, differentiation, and evaluation agenda |
| Compatibility | [`docs/postgresql-compatibility.md`](../user/reference/postgresql-compatibility.md) | PostgreSQL SQL/wire compatibility matrix, PCI scorecard, and behavioural difference catalogue |
| Architecture | [`docs/internals/architecture.md`](../internals/architecture.md) | Living high-level overview of crate layering, MVCC, storage, indexes, on-disk formats, SQL/query execution, and server/embedded interfaces |
| Readiness rubric | [`docs/project/readiness-rubric.md`](readiness-rubric.md) | Core-subsystem production-readiness scorecard (BARS 1–10 + deterministic `cargo xtask health` telemetry), updated at every milestone close |
| Roadmap | [`docs/project/roadmap.md`](roadmap.md) | The direction: active milestone, high-level upcoming milestones, later backlog, and completed summary |
| Milestone | `docs/milestones/NNNN-<slug>.md` | One goal for one area: high-level design while `planned` (issues optional), then exit criteria/protocol at activation, then outcome ([rules](../records/milestones/README.md)) |
| Issue | `docs/issues/XXXX-<slug>.md` | One deliverable: its goal, then its behaviour and tests while it is worked on (the spec), then its outcome ([rules](../records/issues/README.md)) |
| ADR | `docs/adr/NNNN-<slug>.md` | Any significant architectural, design, contract, or stack decision ([rules](../records/adr/README.md)) |
| Testing guide | [`docs/internals/testing.md`](../internals/testing.md) | Full testing architecture, rationale for each verification layer, CI workflows, reproduction, and test-writing checklist |
| Suggestion box | [`docs/project/suggestions.md`](suggestions.md) | Friction in the process, tooling, tests or instructions, and small code nits: one dated entry each (`scripts/records.py suggest`), triaged at milestone close. An engine defect or idea is an issue instead |
| Independent review | `docs/reviews/YYYY-MM-DD-<reviewer>.md` | Periodic fresh-agent project assessment; triaged once via an appended `## Triage` section (`scripts/records.py review list`, [rules](../records/reviews/README.md)) |
| Archive | [`docs/records/archive/`](../records/archive/) | Historical, not kept up to date: milestone plans and decision logs (P0–P4), phase specs and logs (Phases 0–71, `phases/`), experiment results, the storage RFC, past reviews |

Milestones, issues and ADRs are records of the same shape: one file each, named `<id>-<slug>.md`,
its state in a front matter, its heading `# <ID> — <title>`. [`scripts/records.py`](../../scripts/records.py) lists, filters,
creates and checks them (`scripts/records.py check` runs before every push); the `records` skill
([`.claude/skills/records/`](../../.claude/skills/records/)) and [`AGENTS.md`](../../AGENTS.md) say how to work with them.

### Identifiers

Each kind of identifier has one form, used everywhere (prose, code comments, front matter):

| Kind | Form | Example |
| --- | --- | --- |
| Milestone | `MS-NNNN` (4-digit sequential) | `MS-0006` |
| Issue | `IS-XXXX` (4 lowercase Crockford Base32 chars with ≥ 1 letter; legacy issues use 4 digits) | `IS-0045` |
| Decision | `ADR-NNNN` (4-digit sequential) | `ADR-0034 decision 5` |
| Format and check rules | letter and number | `G7` |
| Phase (history, up to 2026-12-03) | `Phase N` | `Phase 40` |

New issues use random 4-character lowercase Crockford Base32 IDs (`0-9`, `a-z` without `i/l/o/u`,
with at least one letter) so parallel sessions never collide on issue IDs. Milestones and ADRs are
created rarely and keep 4-digit sequential IDs, checking `origin/main` before allocating the next
number.

A code comment says why the code is so and cites a decision (`ADR-NNNN`) or a rule, not the
issue or phase that wrote it: that history is in `git blame` and the commit's issue.
`cargo xtask check-disallowed` fails on any `Phase N` or `IS-XXXX` reference in Rust under
[`crates/`](../../crates/) or [`tests/`](../../tests/), on a reference to a record or phase that does not exist, and on the old
forms (an ADR number after a space, an issue as a hash and its number).

### Issue workflow

**Planned milestones stay high-level (issues optional):** a `planned` milestone keeps only its
high-level goal, rough design, and scope; do not pre-split a full issue queue before activation,
since detailed specs go stale as the engine evolves. Attaching individual `IS-XXXX` issues to a
`planned` milestone is optional (for concrete follow-ups or known defects that clearly belong
there). Full issue decomposition, `## Exit criteria`, and `## Protocol` are written and verified
against the live codebase when the milestone is activated.

The next issue is the one in progress, else a P0 issue of any milestone or none, else the
highest priority (then oldest created, then lowest id) planned issue of the active milestone;
only one whose dependencies are done (`scripts/records.py issue next`). P0 is for urgent work
outside the milestone order: a data-safety, liveness or resource-bound defect, a public API defect,
a blocker of the work; [issues](../records/issues/README.md) defines each class.

1. **When picking an issue:** `scripts/records.py issue start IS-XXXX` (sets `status:
   in-progress`), committed with the first work, measurements and probes included: the status
   is how another session sees the issue is taken, and `records.py check` refuses a commit
   whose subject names a planned issue. If it changes behaviour or public
   API, add `## Behavior` and `## Tests` to its file (that is its spec, written before the code).
2. **When closing an issue** (in the closing commit): run closeout checks, pause to review the
   whole session (including verification) and log any unexpected friction, slowdown, workaround,
   ambiguity, or mismatch via `scripts/records.py suggest IS-XXXX "..."`, write `## Outcome`
   (delivered as specified or what differed, measurements with their protocol, the gate the claim
   rests on), write or amend an ADR if a significant decision was made or changed, file each
   follow-up as a new issue (`scripts/records.py issue new`), update [`README.md`](../README.md) if architecture,
   crates or public capabilities changed, run `scripts/records.py issue close IS-XXXX` (sets
   `status: done` and `closed: <date>` and prints closeout reminders) and `scripts/records.py
   check`, and include `Friction / suggestions:` in the close report (`none` only if nothing
   caused friction or needed a workaround).

An issue is one deliverable with a checkable goal; a list of loosely related items is several
issues. Commits of an issue end their subject with its ID:
`A bulk fetch reads a group's chunks in one file read (IS-0044)`.

### ADR lifecycle

Write a concise ADR (~30–60 lines, as in `ADR-0045`; `scripts/records.py adr new "Title" --issue
IS-XXXX`, which defaults to `status: accepted` — pass `--proposed` for a draft) or a dated
amendment (`scripts/records.py adr amend ADR-NNNN --issue IS-XXXX`) whenever a change makes or
alters a significant architectural, design, contract, or stack decision — anything that shapes
future work, crosses subsystem boundaries, commits to a persisted/wire/public contract, or
deliberately rejects a major alternative (for example: on-disk or wire formats, crate/subsystem
boundaries, public API or SQL/DDL semantics, concurrency/recovery/memory-budget mechanisms,
toolchain/stack choices, or deliberate non-choices). Skip ADRs for local optimizations within an
existing design, bug fixes, and UI polish.

The body of an accepted ADR is not rewritten. A reversed decision gets a new ADR
(`superseded-by` in the old one's front matter); anything smaller is a dated amendment in the
same commit as the change (`amended-by` when another ADR amends it). An ADR never promises what
the code does not do. An ADR or code comment cites only ADRs that already exist
(`cargo xtask check-disallowed` refuses the others): run `adr new` before the first comment that
cites the new ADR. When an issue must cite an ADR that a later issue writes, reserve it with
`scripts/records.py adr new "Title" --issue ISS-later --proposed`; the reservation may keep the
template's text while that issue is open, and the issue writes its body and sets it
`accepted`. `scripts/records.py check` refuses ADRs with unfilled template placeholders
and prints non-blocking notes when an active milestone has 0 open issues, an `in-review`
milestone awaits sign-off (or gained open issues), or a planned milestone has all issues done.

## Work

- **Reference-first design ([Reference implementations](references.md)):** at milestone activation
  (and before any non-trivial standalone architectural, planner, storage, or write-path change),
  inspect 2–3 relevant engines in `refs/` (`./scripts/fetch-refs.py [name ...]`; add a missing repo
  or sparse path first) for proven algorithms, invariants, failure modes, and trade-offs against
  RizzDB's constraints ([ADR-0011](../records/adr/0011-deterministic-io-and-simulation.md),
  [ADR-0050](../records/adr/0050-minimal-runtime-dependency-surface-and-optional.md), `unsafe_code = "deny"`).
  For multi-area milestones, split the study across parallel read-only subagents. Study — never
  copy code; record verified `refs/<repo>/<path>` pointers under `## References` (required on
  `active`/`in-review` milestones alongside `## Exit criteria` and `## Protocol`, and included in
  issue and ADR templates) and append useful new pointers to
  [`docs/project/references.md`](references.md).
- **Fix the class, not the line:** Before patching any P0/P1 or recurring defect, check whether a
  type-enforced boundary (e.g., RAII metered buffers or resolved-vs-raw row guards), a
  single-authority classifier, a shared error taxonomy, or an adversarial perturbation /
  fault-injection oracle eliminates the entire defect class instead of a single call site. When the
  right systemic design is unclear, pause and discuss options with the user rather than shipping a
  local workaround.
- **Implementation** by the coordinator or by subagents, with the cheapest model and effort
  that does the job. Briefs and reports are short.
- **Tests ([Testing & Verification Guide](../internals/testing.md)):** new behaviour has a test; a defect's fix has a test in
  the same commit. Follow the [Testing & Verification Guide](../internals/testing.md) for verification layers, deterministic
  seeding (`RIZZDB_SEED=`), `SimVfs`/`SimClock`, and grouped integration binaries.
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
- **Oracles are the gate, audits feed them:** a milestone's correctness gate is a set of
  permanent automatic oracles (differentials, type/value agreement, resource-bound fuzzing,
  index-versus-scan agreement, crash recovery) that run in CI, not a count of audit findings
  ([ADR-0077](../records/adr/0077-target-architecture-one-plan-and-executor.md)).
- **Scoped blind Red-Team as a source of oracle cases:** on milestones that change storage,
  transactions, SQL semantics, or server/pgwire — and periodically whenever a milestone adds major
  SQL or transactional surface — run one round of fresh read-only agents split across the affected
  domains (Storage/Durability, Txn/Concurrency/Indexes, SQL/Semantics, Server/pgwire) with no
  access to [`docs/records/reviews/`](../records/reviews/), [`docs/records/issues/`](../records/issues/),
  [`docs/records/milestones/`](../records/milestones/), or `git log`, asked to report only verifiable P0/P1 defects
  with a concrete trigger path. Each confirmed finding is fixed as a class and turned into an oracle
  case or generator rule; a milestone does not use "an audit round with zero findings" as an exit
  criterion, and rounds are not repeated until one comes back empty.
- **Rule of 3 (refactor instead of patching):** when P0 defects return to the same module or
  invariant three or more times across 1–2 milestones, stop point-patching and schedule a
  structural consolidation issue that enforces the invariant by construction (typed IR, shared
  state machine, or checked wrapper) rather than opt-in checks.

## Definition of done

- **Before every push:** run `scripts/check-closeout.py --pre-push` (1:1 parity with push
  [`ci.yml`](../../.github/workflows/ci.yml); see the [Testing & Verification Guide](../internals/testing.md)), chained with `&&` so a failing check stops the
  push: `scripts/check-closeout.py --pre-push && git push origin HEAD:main`. Never chain with `;`.
- **SQL- and server-visible exit criteria must be verified over `pgwire`:** any issue or milestone
  exit criterion about SQL behavior, session state, cancellation, `COPY`, wire types/OIDs, or
  server error handling must be verified against `rizzdb-server` over `pgwire` (not solely via
  embedded `Database::execute`), because wire framing, parameter binding, transaction-state
  transitions, and concurrency scheduling differ at the server boundary.
- **At issue close, once:** run `scripts/check-closeout.py --pre-push` plus any relevant deep
  checks (`--differentials`, [`scripts/check-closeout.py`](../../scripts/check-closeout.py), or `gh workflow run nightly.yml`), and a
  crash campaign ([`scripts/crash-campaign.py`](../../scripts/crash-campaign.py)) when touching durability or recovery.
- **At milestone close:** a green full [`nightly.yml`](../../.github/workflows/nightly.yml) run on the milestone-closing commit (covering
  `build-artifacts`, `full`, `lsm-tiny`, `differentials`, `storage-column`, `fuzz-smoke`,
  `pg-drivers`, `blackbox`, `pg-compat`, `orm-compat`, and `macos-smoke`) before closing the milestone
  (`scripts/records.py milestone close MS-NNNN`).
- **Say which gate a claim rests on:** the hosted run (short CI or full matrix) or "local
  checks only".
- No `unsafe` without an ADR. No new dependency without a note in the commit message.
- [`README.md`](../README.md), [`docs/internals/architecture.md`](../internals/architecture.md), and ADRs agree with the code.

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
- **Evidence on older commits names both commits.** A finding reproduced on the commit before a
  fix cites the parent and the fix ("on `a1b2c3d`, the parent of the fix `e4f5a6b`"), never a bare
  hash beside an issue id, which reads as the fix.
- The engine is measured as it would be deployed (maintenance, preallocation and GC on).
- **Release A/B ([`scripts/bench-smoke.py`](../../scripts/bench-smoke.py)):** a milestone or hot-path issue that sets "no
  performance regression" measures it with this script on one host: `--baseline-bin-dir B
  --bin-dir C` runs both release builds with their rounds interleaved (or `--save-baseline` with
  one build and `--compare` with the other). It runs `oltp-embedded`, `fts-probe`,
  `eshop-analytics` and the `items` suite of `rizzdb-sqlbench` ([`crates/rizzdb-bench/suites/items/`](../../crates/rizzdb-bench/suites/items/);
  DML on a fresh copy of the loaded database each round), takes the median per metric, and fails
  on a metric more than 10% slower, a changed `explain_*` plan or changed query rows. A flagged
  sub-millisecond query is confirmed with instruction counts (next rule) before it counts. On the
  bench host, `engine-ab` also runs the build against itself and judges each metric past that
  A/A delta (`--save-comparison` / `--noise`). A change to a write path runs the local A/B first:
  `scripts/bench-smoke.py --suites sql --baseline-bin-dir B --bin-dir C` covers `dml.json`.
- **Micro-latency A/B on a noisy host:** medians under ~50 µs on a 2-vCPU devbox swing by tens of
  percent between alternations; compare callgrind instruction counts instead. For a flagged
  `items` query this is one command: `scripts/bench-smoke.py --callgrind --queries NAME,...
  --baseline-bin-dir B --bin-dir C` counts each query's main-thread instructions per run (warmups
  and opening subtracted) for both builds and applies the threshold to them. Elsewhere, run
  `valgrind --tool=callgrind`, taking the median of several interleaved runs per side (single runs
  vary by a few percent). Collect only the call in question (`--toggle-collect='<rizzdb::Database>::facets'`)
  and compare `callgrind_annotate` totals. Under valgrind the background maintenance falls
  behind, so a read that a background index serves can fall back to a scan; check that both
  sides took the same path before comparing them.
- **Compare with a reference first.** When a performance question is about a workload a
  reference database is built for (a column scan, an aggregate, a point read, a cold first
  query), run the same data and query on it (DuckDB, SQLite, ClickHouse, RocksDB: the released
  package, sources in `refs/`) in the session's own environment before designing or discussing a
  fix. It takes minutes and says whether the engine is near, a few times off or far off, and
  which layout or algorithm to read in `refs/`. Its method and figures go into the issue. No
  approval is needed for it; a deployed check follows only when the decision depends on it.
- **The production demo is not a measurement host.** Routine CPU/warm iteration runs in the
  development session; decision-grade storage, cold-cache, and comparison runs execute on the
  dedicated GCE bench VM ([Measurement Host on Google Cloud](bench-gcp.md)); the production
  service is measured only for a milestone's final figures.

### Structural & production-readiness metrics

RizzDB tracks core code quality across disjoint core subsystems (the core production crates;
[`experimental/`](../../experimental/) is excluded) in
[Production Readiness Rubric](readiness-rubric.md):

- **Readiness before new features:** do not activate new feature milestones while any core
  subsystem is in `Rewrite` or `Harden` (`Readiness < 7.0`) or carries open structural P0/P1
  defects.
- **Prep on touch (at milestone activation):** when a milestone touches a subsystem marked
  `Prep on touch` (`Det-Struct < 5.5` or `Health < 7.0`), its first 1–2 issues pay down the named
  structural hotspot before adding new surface. `## Exit criteria` records the `cargo xtask health`
  baseline for touched subsystems and names the new automated oracle covering any newly added
  surface (static file-existence `oracle_gaps == 0` alone is not sufficient).
- **CI ratchet (on every push):** `cargo xtask health --check` runs in `--pre-push` and `ci.yml`
  to enforce 100% core file assignment, valid oracle paths, zero unapproved new `> 1,500`-LOC
  files, zero growth in `direct_vfs_handles` or `// mem-bounded:` markers, and no `Det-Struct`
  regression `> 0.2` against [`docs/project/health-baseline.json`](health-baseline.json).
- **No self-graded BARS inflation (at milestone review / close):** run
  `cargo xtask health --update-baseline`, record the `before → after` structural delta in
  `## Retrospective`, and update telemetry and `Action` in
  [Production Readiness Rubric](readiness-rubric.md). `Readiness` moves **down** automatically on
  an open structural P0 or Rule-of-3 recurrence, and moves **up** only on an independent review
  ([`docs/records/reviews/`](../records/reviews/README.md)) or a newly verified oracle class.

## Tooling

- **No new shell scripts, and no awk, sed or grep over source code.** [`scripts/check-scripts.py`](../../scripts/check-scripts.py)
  fails on a tracked `*.sh` file that is not a listed entry shim.
- **A check that reads Rust sources is Rust:** a rule in [`tools/xtask`](../../tools/xtask), over tokens
  (`cargo xtask ...`), with a fixture whose marked lines it must report exactly and a unit test.
- **Everything else is Python:** standard library only, a unit test under [`scripts/tests/`](../../scripts/tests/) for
  its logic, external commands through `subprocess` with their exit status checked. Formatting and
  lint rules live in [`ruff.toml`](../../ruff.toml) (`line-length = 100`), enforced by [`scripts/check-scripts.py`](../../scripts/check-scripts.py)
  (`ruff check` + `ruff format --check`, matching `cargo fmt --check` for Rust).
- **Shell only as an entry shim:** when something outside the repository executes a path, that
  file starts the real program and does nothing else (at most 40 lines). One older exception
  is listed beside the shim in [`scripts/check-scripts.py`](../../scripts/check-scripts.py): the permission hook under
  [`.claude/hooks/`](../../.claude/hooks/), which an agent does not rewrite on its own.
- **Before adding a tool or a rule, ask whether it is needed.** A check nobody would miss is
  deleted, not ported.
- **Uncommitted work stays recoverable.** Set work aside with `git stash -u` (plain
  `git stash` leaves new files behind for a later `git add` to pick up). Keep a temporary
  diagnostic change as a patch file and drop it with `git apply -R`, not `git checkout <file>`,
  which also discards real edits in that file.

## Conventions

Documents and commits are in English. A commit subject says what changed and ends with its
issue (`(IS-XXXX)`) when it belongs to one. Living docs ([`AGENTS.md`](../../AGENTS.md), process/testing/reference
guides, operational docs, READMEs) state current rules and behavior only — no dates,
decision-log provenance, milestone/phase history, or hardcoded counts of enumerable workspace
items (crates, subsystems, workflows, suites, or table rows — adding an item must not require
renumbering prose); history belongs in ADRs, issues, milestones, and `git log`. In user-facing
docs ([`README.md`](../README.md), `docs/*.md`, [`experimental/README.md`](../../experimental/README.md)),
always format `ADR-NNNN`, `MS-NNNN`, `IS-XXXX`, and tracked repository file/directory path
references as clickable relative Markdown links rather than bare IDs or unlinked paths, and use
human-readable titles (rather than raw filenames or relative paths) as the link text when linking
to documentation pages.
