# AGENTS.md

- Status, architecture as built, invariants, direction: [README.md](README.md)
- Prototype scope and phases: [docs/prototype-plan.md](docs/prototype-plan.md); current milestone:
  [docs/p3-plan.md](docs/p3-plan.md) (consolidation), next: [docs/p4-plan.md](docs/p4-plan.md)
- How work is done: [docs/development-process.md](docs/development-process.md). **Prototype mode is in force**
  (its first section): one review per phase, full checks once at phase close, short records.
- Decisions: [docs/adr/](docs/adr/README.md) — template in `docs/adr/template.md`. An accepted
  ADR's body is not rewritten; cuts and changes are dated amendments in the same commit.
- Phase specs: `docs/specs/` (about 600 lines at most) — template in
  [docs/templates/phase-spec.md](docs/templates/phase-spec.md); implementation notes and review
  logs go to `docs/specs/logs/`
- Decisions taken under delegation: one row each in [docs/p2-decision-log.md](docs/p2-decision-log.md)
- Noticed friction or an improvement? Append a line to [docs/suggestions.md](docs/suggestions.md).
- Stop and ask the user before: changing a milestone exit criterion, deferring a safety or
  resource-bound defect, skipping a required review, spending above the plan's limits.
- Independent reviews: `docs/reviews/` — do not read existing files there when writing your own
  review unless explicitly asked.
- Reference databases: [docs/references.md](docs/references.md), sources in `refs/` (`./scripts/fetch-refs.sh`)
- Mainline development: commit and push directly to `main`, also from cloud sessions (no
  feature or session branches). Docs are in English.

## Commands

Setup (once): `cargo install cargo-nextest --locked`. The toolchain is pinned in `rust-toolchain.toml`.
For the script lint: `pip install ruff shellcheck-py` (`shellcheck` is missing in the cloud
environment: there `CHECK_SCRIPTS_SKIP_SHELLCHECK=1`, and claims say "shellcheck not run").

Before every push (a few minutes; CI runs the same on code pushes):

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --workspace --lib --bins -- -D warnings   # no dev-dependency, so no `testing` feature
scripts/check-disallowed.sh
cargo nextest run --workspace --profile ci   # leaves out tests of 10 s or more (.config/nextest.toml)
```

Full checks, at phase close only (prototype mode; in CI: the hand-started matrix,
`gh workflow run ci.yml`):

```bash
cargo nextest run --workspace
cargo test --doc --workspace
cargo nextest run --workspace --release --profile differentials   # the differentials in release (debug cross-checks off)
cargo clippy --workspace --all-targets --release -- -D warnings
RUSTFLAGS="--cfg loom -D warnings" CARGO_TARGET_DIR=target/loom cargo test -p nexdb-txn -p nexdb-lsm -p nexdb-index --release --lib loom_   # 45 loom tests
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features
scripts/check-bench-plain.sh                         # the measurement build (no `verify`) runs
cargo check -p nexdb-base --all-targets && cargo check -p nexdb-index --all-targets && cargo check -p nexdb-log --all-targets \
  && cargo check -p nexdb-lsm --all-targets && cargo check -p nexdb-txn --all-targets \
  && cargo check -p nexdb-model --all-targets   # each crate alone (warnings accepted)
NEXDB_LSM_TINY=1 cargo nextest run --workspace       # tiny LSM settings everywhere (CI job lsm-tiny)
NEXDB_STORAGE=column cargo nextest run --workspace   # new tables column-primary (CI job storage-column)
```

When `scripts/` changes (CI: `scripts.yml`): `scripts/check-scripts.sh` (`bash -n`, `shellcheck`,
`ruff`, `py_compile`).

Optional in prototype mode. For a move or split commit (Phase 29b, 29c) both `scripts/check-move.py REV` and
`scripts/check-mir.sh REV` (MIR equality before and after, minutes and a few GB of scratch
space) must pass. A move between crates is checked with `scripts/check-mir.sh REV
--no-mir-inline --inlined-release-report` (MIR inlining off in release for the verdict,
decision log row 100; the second, inlined release run prints its differences as "to be
explained" and the log explains each); a split inside a crate must be equal as built.

Reproduce a randomized failure: `NEXDB_SEED=<seed> cargo nextest run <test>`.
