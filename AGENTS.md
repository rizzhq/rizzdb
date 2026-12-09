# AGENTS.md

- Name: the project was called **nexdb** until 2026-11-30 (renamed to rizzdb). Older commit
  messages, logs and the GCP bench resources (`docs/bench-gcp.md`) still use the old name.
- Status, architecture as built, invariants, direction: [README.md](README.md)
- Strategy: [docs/roadmap.md](docs/roadmap.md) (the active milestone, the next ones). A milestone
  `MS-NNNN` in [docs/milestones/](docs/milestones/README.md) holds its goal, exit criteria and
  protocol. Work is tracked as issues `ISS-XXXX` in [docs/issues/](docs/issues/README.md) (no
  GitHub Issues), one at a time; the issue file is its spec and its outcome. New issues get a
  collision-free 4-character lowercase Crockford Base32 ID (historical issues use 4-digit
  sequential IDs). Use the `records` skill and `scripts/records.py` (`issue next` says what to
  work on; [issue workflow](docs/development-process.md#issue-workflow)). Commit
  subjects end with `(ISS-XXXX)`. History (milestones P0–P4, Phases 0–71, old reviews and
  results): `docs/archive/`.
- How work is done: [docs/development-process.md](docs/development-process.md)
- Decisions: `ADR-NNNN` in [docs/adr/](docs/adr/README.md), records like issues. Write a concise
  ADR (`scripts/records.py adr new "Title" --issue ISS-XXXX`, ~30–60 lines like `ADR-0045`) or a
  dated amendment (`### YYYY-MM-DD, ISS-XXXX`) in the same commit whenever a change makes or alters
  a significant architectural, design, contract, or stack decision — anything that shapes future
  work, crosses subsystem boundaries, commits to a persisted/wire/public contract, or deliberately
  rejects a major alternative (for example: on-disk or wire formats, crate/subsystem boundaries,
  public API or SQL/DDL semantics, concurrency/recovery/memory-budget mechanisms, toolchain/stack
  choices, or deliberate non-choices like `ADR-0045`). Skip ADRs for local optimizations within an
  existing design, bug fixes, and UI polish. An accepted ADR's body is never rewritten.
- Identifiers: milestone `MS-NNNN`, issue `ISS-XXXX`, decision `ADR-NNNN`, rule `G7`, everywhere in that form; code
  comments cite decisions and rules, not issues or phases
  ([identifiers](docs/development-process.md#identifiers))
- Suggestion box ([docs/suggestions.md](docs/suggestions.md)): noticed friction in the process,
  tooling, tests, or docs, or a small out-of-scope nit? Log it right away with
  `scripts/records.py suggest ISS-XXXX "What happened, what it cost, what would avoid it"` (do not
  fix out-of-scope nits inside the current issue). Engine defects and features are issues
  (`scripts/records.py issue new`). Triage happens at **milestone close or once ≥ 5 open entries
  accumulate** (whichever comes first).
- Issue close checklist (do not rely on `.claude/skills/` alone): write `## Outcome`, run
  `scripts/records.py issue close ISS-XXXX` (check its closeout reminders), add or amend an ADR if
  a significant decision was made or changed, update `README.md` if crates/architecture/public
  capabilities changed, run the full closeout checks, and include a 1-line
  `Friction / suggestions:` line in the close report (listing entries added to `docs/suggestions.md`,
  or `none`).
- Engine changes help every user, not a benchmark or the demo: no special case for one query,
  schema or dataset, no default tuned to one deployment
  ([process, "Measurements"](docs/development-process.md#measurements)).
- Stop and ask the user before: changing a milestone exit criterion, deferring a safety or
  resource-bound defect (filing it below P0), spending above the plan's limits.
- Independent reviews: `docs/reviews/` (past ones in `docs/archive/reviews/`) — do not read
  existing files in either when writing your own review unless explicitly asked.
- Reference databases: [docs/references.md](docs/references.md), sources in `refs/` (`./scripts/fetch-refs.py`)
- Performance question? First run the same data and query on a reference database here in
  the session (minutes, no approval needed), then design; measure on a service of its own, not
  the production demo ([process, "Measurements"](docs/development-process.md#measurements)).
- Mainline development: commit and push directly to `main`, also from cloud sessions (no
  feature or session branches). Docs are in English.

## Commands

Setup (once): `cargo install cargo-nextest --locked`. The toolchain is pinned in `rust-toolchain.toml`.
Optional faster linking locally (CI already uses `mold`): install `mold` or `lld` and export
`CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-fuse-ld=mold"` (do not hardcode
a linker in `.cargo/config.toml` so clean machines without `mold` still build).
For the script lint: `pip install ruff==0.16.9 shellcheck-py` (`shellcheck` is missing in the cloud
environment: there `CHECK_SCRIPTS_SKIP_SHELLCHECK=1`, and claims say "shellcheck not run").

Integration tests are consolidated into grouped binaries (`tests/fast/main.rs`, `tests/diff/main.rs`,
`tests/slow/main.rs`, or `tests/suite/main.rs`; only tests needing a custom `#[global_allocator]` or
standalone release differential binary stay top-level) — add new integration test modules to an
existing binary rather than adding new top-level `tests/*.rs` crates.

Before every push (fast local gate via `scripts/check-closeout.py --pre-push`; CI `fast` also runs
`clippy --lib --bins`, `cargo doc --workspace --no-deps`, uncached `xtask`, and `frontend` — run
those locally too when changing public docs/API or `#[cfg(feature = "testing")]`):

```bash
scripts/check-closeout.py --pre-push   # runs the 5 fast checks below
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo xtask check-disallowed           # caches clippy.toml fixture hash in target/; set XTASK_NO_CACHE=1 to force
scripts/records.py check               # issues, ADRs, and suggestion box (prints open suggestion count)
cargo nextest run --workspace --exclude rizzdb-bench --profile ci   # fast tier, fails tests > 15 s (.config/nextest.toml)
```

Full checks, once at issue close (run all at once via `scripts/check-closeout.py`, or in CI via
`nightly.yml`, every night and by hand, `gh workflow run nightly.yml`):

```bash
scripts/check-closeout.py                            # runs the full closeout matrix below (`--fast` skips lsm-tiny/storage-column)
cargo nextest run --workspace
cargo test --doc --workspace
scripts/check-closeout.py --differentials            # the differentials in release, scoped to the exact targets in .config/nextest.toml
cargo clippy --workspace --all-targets --release -- -D warnings
RUSTFLAGS="--cfg loom -D warnings" CARGO_TARGET_DIR=target/loom cargo test -p rizzdb-txn -p rizzdb-lsm -p rizzdb-index --release --lib loom_   # 45 loom tests
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features
scripts/check-bench-plain.py                         # the measurement build (no `verify`) runs
cargo check -p rizzdb --no-default-features --all-targets   # embedded no-TLS build (ADR-0050)
cargo check -p rizzdb-base --all-targets && cargo check -p rizzdb-index --all-targets && cargo check -p rizzdb-log --all-targets \
  && cargo check -p rizzdb-lsm --all-targets && cargo check -p rizzdb-txn --all-targets \
  && cargo check -p rizzdb-model --all-targets   # each crate alone (warnings accepted)
RIZZDB_LSM_TINY=1 cargo nextest run --workspace       # tiny LSM settings everywhere (CI job lsm-tiny)
RIZZDB_STORAGE=column cargo nextest run --workspace   # new tables column-primary (CI job storage-column)
```

When `scripts/` changes (CI: `scripts.yml`): `scripts/check-scripts.py` (`bash -n`, `shellcheck`,
`ruff`, `py_compile`).

When `web/` or frontend assets change (CI: `frontend` job in `ci.yml`): run
`(cd web && npm run check)` (`tsc --noEmit` + Vite build into untracked `web/dist/shop/` and
`web/dist/otel/`, served at runtime via `--assets-dir` / `RIZZDB_ASSETS_DIR`, defaulting to
`web/dist`), and run an interactive headless-browser walkthrough (Playwright + Chrome) capturing
and visually inspecting screenshots of the key views/interactions with zero console/page errors
before pushing. Do not commit generated bundles under `web/dist/`.

Source lints and the line count are Rust (`tools/xtask`, tested with the workspace):
`cargo xtask check-disallowed`, `cargo xtask count-lines`. Scripts are Python; the only shell
file is the bench VM's entry shim. **Do not add shell scripts or awk/sed over source code**
([process, "Tooling"](docs/development-process.md#tooling)).

Optional, for a move or split commit: `scripts/check-move.py REV` and `scripts/check_mir.py REV`
(for a move between crates add `--no-mir-inline --inlined-release-report`).

Reproduce a randomized failure: `RIZZDB_SEED=<seed> cargo nextest run <test>`.
