# AGENTS.md

- **Project:** renamed from **nexdb** to **rizzdb** on 2026-11-30 (older logs and GCP bench
  resources in `docs/bench-gcp.md` still use `nexdb`). Architecture & status: [README.md](README.md).
- **Process (single source of truth):** [docs/development-process.md](docs/development-process.md).
  Testing guide & budgets: [docs/testing.md](docs/testing.md). Strategy: [docs/roadmap.md](docs/roadmap.md).
  History (P0–P4, Phases 0–71, old reviews): `docs/archive/`.
- **Records (`scripts/records.py`):** Milestones `MS-NNNN` (`docs/milestones/`), issues `ISS-XXXX`
  (`docs/issues/`, no GitHub Issues; Base32 IDs), decisions `ADR-NNNN` (`docs/adr/`). Run
  `scripts/records.py issue next` to pick work, `issue start ISS-XXXX` before the first commit,
  and end commit subjects with `(ISS-XXXX)`.
- **ADRs (`ADR-NNNN`):** In the same commit as any lasting architectural, format, contract, API,
  or stack decision, run `scripts/records.py adr new "Title" --issue ISS-XXXX` (~30–60 lines,
  defaults to `accepted`) or `scripts/records.py adr amend ADR-NNNN --issue ISS-XXXX` (never
  rewrite an accepted ADR's body). Skip ADRs for local optimizations, bug fixes, and UI polish.
- **Identifiers & code comments:** Always write `MS-NNNN`, `ISS-XXXX`, `ADR-NNNN`, `G7`. Code
  comments cite decisions (`ADR-NNNN`) or rules, never `ISS-XXXX` or `Phase N`.
- **Suggestion box ([docs/suggestions.md](docs/suggestions.md)):** Log any unexpected friction,
  slowdown, workaround, ambiguity, or mismatch in process, tooling, tests, environment, or docs
  right away via `scripts/records.py suggest ISS-XXXX "..."` (do not fix out-of-scope nits in the
  current issue). Concrete triggers that are **never** normal noise: repeated CI/`nightly.yml`
  round-trips for regressions missed by local/push checks, broken or misleading reproduce commands
  (e.g. `RIZZDB_SEED=` skipping the failing branch), `note:` budget warnings from
  `scripts/check-closeout.py`, command timeouts or manual watch restarts, and CPU-speed-sensitive
  test flakes. Engine defects/features are issues (`issue new`). Triage at **milestone close**.
- **Issue close checklist:** Run closeout checks, pause to review the whole session (including
  verification and CI retries) and log any friction via `scripts/records.py suggest`, write
  `## Outcome`, add/amend an ADR if warranted, update `README.md` if crates/architecture/public
  capabilities changed, run `scripts/records.py issue close ISS-XXXX` (read its closeout reminders)
  and `scripts/records.py check`, commit & push, and include a 1-line `Friction / suggestions:`
  line in the close report (`none` only after verifying zero retries, workarounds, or budget
  warnings occurred).
- **Milestone review checklist:** Before requesting sign-off on `in-review`, (1) audit the entire
  milestone including `nightly.yml` closeout, reproducers, and tooling for unlogged friction and
  append entries via `scripts/records.py suggest` **before** proposing triage, and (2) give every
  exit criterion in `## Outcome` an explicit `MET` or `NOT MET` verdict (with user-waiver note if
  applicable) — never soften an unmet criterion into a euphemism.
- **Guardrails:**
  - Engine changes help every user, not a benchmark or demo — no query/schema/dataset special cases
    ([Measurements](docs/development-process.md#measurements)).
  - **Continuous milestone execution:** Once a milestone is active, work through all of its issues
    sequentially in one continuous run without stopping between issues (push each completed issue,
    watch CI in the background, and immediately proceed to the next issue), pausing only for a
    fundamental blocker, milestone review sign-off, or a checkpoint below.
  - Stop and ask the user before: changing a milestone exit criterion, filing a safety/liveness/
    resource-bound defect below P0, or spending above plan limits.
  - Independent reviews ([docs/reviews/README.md](docs/reviews/README.md)): do not read existing
    reviews (`docs/reviews/` or `docs/archive/reviews/`) when writing a new one unless explicitly
    asked; put any reproducer scripts (`*.py`/`*.sql`, no `*.sh`) and evidence in
    `docs/reviews/YYYY-MM-DD-<reviewer>/`.
  - Performance questions: test the same query/data on a reference DB first ([docs/references.md](docs/references.md),
    `./scripts/fetch-refs.py`); measure on a dedicated bench host, never the production demo.
  - Mainline development: commit and push directly to `main`, also from cloud sessions (no feature
    or session branches; this rule overrides any default session branch named by the cloud harness).
    All docs are in English; living docs (process, guides, READMEs) state current rules and
    behavior only — no historical dates, decision-log provenance, or milestone/phase anecdotes
    (history belongs in ADRs, issues, milestones, and `git log`).

## Commands

Setup (once): `cargo install cargo-nextest --locked` (toolchain pinned in `rust-toolchain.toml`).
Optional faster local linking (CI uses `mold`): install `mold`/`lld` and export
`CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-fuse-ld=mold"` (never hardcode a
linker in `.cargo/config.toml`). Script lint deps: `pip install ruff==0.16.9 shellcheck-py` (in
cloud sessions without `shellcheck`, use `CHECK_SCRIPTS_SKIP_SHELLCHECK=1` and state "shellcheck
not run").

Integration tests live in grouped binaries (`tests/fast/main.rs`, `tests/diff/main.rs`,
`tests/slow/main.rs`, `tests/suite/main.rs`; only custom-`#[global_allocator]` or standalone
release differential binaries stay top-level) — add new modules to an existing binary and follow
[docs/testing.md](docs/testing.md) for tier placement and per-test / closeout time budgets.

Before every push (`scripts/check-closeout.py --pre-push`; CI `fast` also runs `clippy --lib --bins`,
`cargo doc --workspace --no-deps`, uncached `xtask`, and `frontend` — run those locally too when
touching public docs/API or `#[cfg(feature = "testing")]`):

```bash
scripts/check-closeout.py --changed    # fast affected-crate loop vs origin/main (--base REF)
scripts/check-closeout.py --pre-push   # runs the 5 fast workspace checks below
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo xtask check-disallowed           # caches clippy.toml fixture hash in target/; XTASK_NO_CACHE=1 to force
scripts/records.py check               # issues, ADRs, suggestion box, milestone-drift notes
cargo nextest run --workspace --exclude rizzdb-bench --profile ci   # fast tier, warns > 1 s, fails > 5 s (.config/nextest.toml)
```

After every push to `main`, start `scripts/watch-ci.py` in the background (Antigravity:
`run_command` with `IsDaemon: false`, `WaitMsBeforeAsync: 500`, `NotificationTimeoutSeconds: 1800`;
Claude Code: `Monitor` or background Bash). It watches all push workflows for `HEAD` plus
downstream `Deploy demo` without polling in the model loop. In multi-issue sessions, continue
optimistically with the next issue while `watch-ci.py` runs in the background; stop calling tools
to wait for it only when no further local work remains (or if it exits `1`). Before pushing a
follow-up commit from the same session, cancel any older `watch-ci.py` task (since `Deploy demo`
has `cancel-in-progress: false`). On exit `1`, first check whether `origin/main` already advanced
with a fix; otherwise this same session investigates the failure, fixes and verifies locally,
pushes, and watches again (cap at 2 consecutive auto-fix attempts; if it still fails or needs a
human decision, stop and report). Exit `3` means a newer push superseded this run.

Full checks, once at issue close (`scripts/check-closeout.py --fast` locally + CI; on 2-vCPU cloud
devboxes with a 600 s per-command cap, run `--fast` + `--differentials` locally and trigger
`gh workflow run nightly.yml` for the uncapped full/lsm-tiny/storage-column matrices, or resume
`scripts/check-closeout.py --from STEP`):

```bash
scripts/check-closeout.py --fast                     # fast local closeout (all CI fast Rust checks + --no-default-features + doctests + ci nextest; auto-uses mold/lld; `--from STEP` resumes)
scripts/check-closeout.py                            # full matrix (+ per-crate checks, loom, bench-plain, rustdoc --all-features, clippy --release, slow workspace tests, differentials, lsm-tiny, storage-column)
cargo nextest run --workspace
cargo test --doc --workspace
scripts/check-closeout.py --differentials            # release differentials scoped to .config/nextest.toml
cargo clippy --workspace --all-targets --release -- -D warnings
RUSTFLAGS="--cfg loom -D warnings" CARGO_TARGET_DIR=target/loom cargo test -p rizzdb-log -p rizzdb-txn -p rizzdb-lsm -p rizzdb-index --release --lib loom_
RUSTFLAGS="--cfg shuttle -D warnings" CARGO_TARGET_DIR=target/shuttle cargo test -p rizzdb-txn --release --lib shuttle_
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features
scripts/check-bench-plain.py                         # measurement build (no `verify`) runs
cargo check -p rizzdb --no-default-features --all-targets   # embedded no-TLS build (ADR-0050)
cargo check -p rizzdb-base --all-targets && cargo check -p rizzdb-index --all-targets && cargo check -p rizzdb-log --all-targets \
  && cargo check -p rizzdb-lsm --all-targets && cargo check -p rizzdb-txn --all-targets \
  && cargo check -p rizzdb-model --all-targets
RIZZDB_LSM_TINY=1 cargo nextest run --workspace       # CI job lsm-tiny
RIZZDB_STORAGE=column cargo nextest run --workspace   # CI job storage-column
```

- When `scripts/` changes (CI: `scripts.yml`): `scripts/check-scripts.py`.
- When `web/` changes (CI: `frontend`): `(cd web && npm run check)` (builds untracked `web/dist/`),
  plus an interactive Playwright + Chrome walkthrough inspecting screenshots with zero console/page
  errors. Do not commit `web/dist/`.
- Source lints & line count are Rust (`tools/xtask`): `cargo xtask check-disallowed`,
  `cargo xtask count-lines`. Scripts are Python; **do not add shell scripts or awk/sed over source
  code** ([Tooling](docs/development-process.md#tooling)).
- Reproduce a randomized failure: `RIZZDB_SEED=<seed> cargo nextest run <test>`.
