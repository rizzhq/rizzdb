# AGENTS.md

- **Project:** renamed from **nexdb** to **rizzdb** on 2026-11-30 (only older logs in
  `docs/records/archive/` still use `nexdb`).
  High-level architecture: [docs/internals/architecture.md](docs/internals/architecture.md).
  Overview & status: [README.md](README.md).
- **Process (single source of truth):** [docs/project/development-process.md](docs/project/development-process.md).
  Docs index by audience: [docs/README.md](docs/README.md) (`docs/user/`, `docs/internals/`,
  `docs/project/`, `docs/records/`). Testing architecture & commands:
  [docs/internals/testing.md](docs/internals/testing.md). Readiness rubric & telemetry:
  [docs/project/readiness-rubric.md](docs/project/readiness-rubric.md). Strategy:
  [docs/project/roadmap.md](docs/project/roadmap.md). History (P0–P4, Phases 0–71, old reviews):
  `docs/records/archive/`.
- **Records (`scripts/records.py`):** Milestones `MS-NNNN` (`docs/records/milestones/`), issues
  `IS-XXXX` (`docs/records/issues/`, no GitHub Issues; Base32 IDs), decisions `ADR-NNNN`
  (`docs/records/adr/`). `planned` milestones keep high-level design only (attaching issues before
  activation is optional; full issue breakdown, exit criteria, and protocol are finalized at
  activation). Run `scripts/records.py issue next` to pick work, `issue start IS-XXXX` before the
  first commit, and end commit subjects with `(IS-XXXX)`.
- **ADRs (`ADR-NNNN`):** In the same commit as any lasting architectural, format, contract, API,
  or stack decision, run `scripts/records.py adr new "Title" --issue IS-XXXX` (~30–60 lines,
  defaults to `accepted`) or `scripts/records.py adr amend ADR-NNNN --issue IS-XXXX` (never
  rewrite an accepted ADR's body). Skip ADRs for local optimizations, bug fixes, and UI polish.
- **Identifiers & code comments:** Always write `MS-NNNN`, `IS-XXXX`, `ADR-NNNN`, `G7`. Code
  comments cite decisions (`ADR-NNNN`) or rules, never `IS-XXXX` or `Phase N`.
- **Suggestion box ([docs/project/suggestions.md](docs/project/suggestions.md)):** Log any unexpected friction,
  slowdown, workaround, ambiguity, or mismatch in process, tooling, tests, environment, or docs
  right away via `scripts/records.py suggest IS-XXXX "..."` (do not fix out-of-scope nits in the
  current issue). Concrete triggers that are **never** normal noise: repeated CI/`nightly.yml`
  round-trips for regressions missed by local/push checks, broken or misleading reproduce commands
  (e.g. `RIZZDB_SEED=` skipping the failing branch), slow-test timeouts or command caps, and
  CPU-speed-sensitive test flakes. Engine defects/features are issues (`issue new`). Triage at
  **milestone close**.
- **Issue close checklist:** Run closeout checks, pause to review the whole session (including
  verification and CI retries) and log any friction via `scripts/records.py suggest`, write
  `## Outcome`, add/amend an ADR if warranted, update `README.md` / `docs/user/` /
  `docs/internals/architecture.md` if crates/architecture/public capabilities changed, run
  `scripts/records.py issue close IS-XXXX` (read its closeout reminders) and
  `scripts/records.py check`, commit & push, and include a 1-line `Friction / suggestions:` line
  in the close report (`none` only after verifying zero retries or workarounds occurred).
- **Milestone review checklist:** Before requesting sign-off on `in-review`, (1) audit the entire
  milestone including `nightly.yml` closeout, reproducers, and tooling for unlogged friction and
  append entries via `scripts/records.py suggest` **before** proposing triage, (2) give every exit
  criterion in `## Outcome` an explicit `MET` or `NOT MET` verdict (with user-waiver note if
  applicable) — never soften an unmet criterion into a euphemism, and (3) run
  `cargo xtask health --update-baseline`, record the `before → after` structural delta in
  `## Retrospective`, and update telemetry and `Action` in
  [docs/project/readiness-rubric.md](docs/project/readiness-rubric.md) (do not self-grade BARS
  `Readiness` upward without an independent review or newly verified oracle class).
- **Guardrails:**
  - **Readiness & Prep on touch:** Do not activate new feature milestones while any core
    production subsystem (excluding `experimental/`) is in `Rewrite`/`Harden` (`Readiness < 7.0`
    in [docs/project/readiness-rubric.md](docs/project/readiness-rubric.md)). When activating a
    milestone that touches a `Prep on touch` subsystem (`Det-Struct < 5.5` or `Health < 7.0`),
    its first 1–2 issues pay down the named structural hotspot before adding new surface.
  - Engine changes help every user, not a benchmark or demo — no query/schema/dataset special cases
    ([Measurements](docs/project/development-process.md#measurements)).
  - **Continuous milestone execution:** Once a milestone is active, work through all of its issues
    sequentially in one continuous run without stopping between issues (push each completed issue,
    watch CI in the background, and immediately proceed to the next issue), pausing only for a
    fundamental blocker, milestone review sign-off, or a checkpoint below.
  - **Fix the class, not the line:** Before patching any P0/P1 or recurring defect, ask whether a
    compile-time/type boundary, single-authority classifier, shared error taxonomy, or adversarial
    perturbation/fault-injection oracle eliminates the whole failure class instead of one call site.
    When an architectural fix is uncertain, pause and open a design discussion with the user rather
    than landing a local patch.
  - Stop and ask the user before: changing a milestone exit criterion, filing a safety/liveness/
    resource-bound defect below P0, or spending above plan limits.
  - Independent reviews ([docs/records/reviews/README.md](docs/records/reviews/README.md)): do not
    read existing reviews (`docs/records/reviews/` or `docs/records/archive/reviews/`) when writing
    a new one unless explicitly asked; put any reproducer scripts (`*.py`/`*.sql`, no `*.sh`) and
    evidence in `docs/records/reviews/YYYY-MM-DD-<reviewer>/`.
  - **Reference-first design:** At milestone activation (and before any non-trivial standalone
    architectural, planner, storage, or write-path change), inspect 2–3 relevant engines in `refs/`
    ([docs/project/references.md](docs/project/references.md), `./scripts/fetch-refs.py`) for
    proven algorithms, invariants, and failure modes (study, don't copy; if the domain lacks a
    strong clone, propose adding one first), and record verified `refs/<repo>/<path>` pointers
    under `## References` (required on `active`/`in-review` milestones alongside `## Exit criteria`
    and `## Protocol`, and included in issue/ADR templates).
  - Performance questions: test the same query/data on a reference DB first
    ([docs/project/references.md](docs/project/references.md), `./scripts/fetch-refs.py`); measure
    on a dedicated bench host, never the production demo.
  - Mainline development: commit and push directly to `main`, also from cloud sessions (no feature
    or session branches; this rule overrides any default session branch named by the cloud harness).
    All docs are in English; living docs state current rules and behavior only — no historical
    dates, decision-log provenance, milestone/phase anecdotes, or hardcoded counts of enumerable
    items (crates, subsystems, workflows, table rows; history belongs in `docs/records/` and
    `git log`). User-facing docs (`README.md` and `docs/user/`) must contain zero internal IDs
    (`ADR-`/`MS-`/`IS-`), internal workspace crate names, or engine-internal jargon (enforced by
    `cargo xtask check-disallowed`).

## Commands

Full testing architecture, tier placement, and verification suites live in
[docs/internals/testing.md](docs/internals/testing.md). Setup (once): `cargo install cargo-nextest --locked`; optional
fast linker (`mold`/`lld`, auto-detected by `scripts/check-closeout.py` on Linux `x86_64`, never
hardcoded in `.cargo/config.toml` — pass `CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-fuse-ld=mold"`
on direct `cargo`/`nextest` calls to reuse `check-closeout.py`'s warm `target/` cache); script
lints: `pip install ruff==0.16.9 shellcheck-py` (if `shellcheck` is absent, use
`CHECK_SCRIPTS_SKIP_SHELLCHECK=1` and state "shellcheck not run").

```bash
scripts/setup-devbox.py --with-cache          # fresh cloud devbox: PG 19 + Python clients + CI-warmed Cargo cache (`scripts/devbox-cache.py restore` for cache only)
cargo nextest run -p <crate> --profile ci     # fast local iteration on one crate
scripts/check-closeout.py --pre-push && git push origin HEAD:main   # gate the push; 1:1 with push ci.yml (split cold builds with --build-only / --no-build)
scripts/check-closeout.py --pre-nightly       # slow tier + column fast + lsm-tiny smoke (`query::fast`, `drift_oracle`, `alloc_telemetry`; split with --build-only / --no-build)
scripts/check-closeout.py --differentials     # release [profile.differentials] oracles (split with --build-only / --no-build)
scripts/check-closeout.py                     # full local closeout matrix (or run `gh workflow run nightly.yml` on 2-vCPU cloud devboxes)
scripts/check-scripts.py                      # required when scripts/ changes (CI: scripts.yml)
RIZZDB_SEED=<seed> cargo nextest run <test>   # exact reproduction of randomized failures
```

- **Fresh cloud devbox (empty `target/`):** before the first `cargo` build, run
  `scripts/setup-devbox.py --with-cache` (or `scripts/devbox-cache.py restore` if PG 19 is
  already installed or not needed) to hydrate the CI-warmed Cargo cache instead of paying a cold
  build.
- When `web/` changes (CI: `frontend`): `(cd web && npm run check)` (builds untracked `web/dist/`),
  plus an interactive Playwright + Chrome walkthrough inspecting screenshots with zero console/page
  errors. Do not commit `web/dist/`.
- Source lints, line count & subsystem health are Rust (`tools/xtask`): `cargo xtask check-disallowed`,
  `cargo xtask count-lines`, `cargo xtask health` (`--json`, `--subsystem <slug>`, `--check`,
  `--update-baseline`). Scripts are Python; **do not add shell scripts or awk/sed over source
  code** ([Tooling](docs/project/development-process.md#tooling)).
- **After every push to `main`:** start `scripts/watch-ci.py` in the background (Antigravity:
  `run_command` with `IsDaemon: false`, `WaitMsBeforeAsync: 500`, `NotificationTimeoutSeconds: 600`
  — hosted non-daemon commands cap at 600 s, so resume watching for >10 min `nightly.yml` runs;
  Claude Code: `Monitor` or background Bash). It watches all push workflows for `HEAD` plus
  downstream `Deploy demo` (and, when `HEAD` ran no `CI`, the nearest commit that did), then the
  latest completed `nightly.yml`, without polling in the model loop. In multi-issue sessions, continue
  optimistically with the next issue while `watch-ci.py` runs in the background; stop calling tools
  to wait for it only when no further local work remains (or if it exits `1`). Before pushing a
  follow-up commit from the same session, cancel any older `watch-ci.py` task (since `Deploy demo`
  has `cancel-in-progress: false`). On exit `1`, first check whether `origin/main` already advanced
  with a fix; otherwise this same session investigates the failure, fixes and verifies locally,
  pushes, and watches again (cap at 2 consecutive auto-fix attempts; if it still fails or needs a
  human decision, stop and report). Exit `3` means a newer push superseded this run. Exit `5`
  means the latest `nightly.yml` failed: treat it like exit `1` unless a later commit already fixes
  it (then rerun `nightly.yml` with `gh workflow run nightly.yml`).
