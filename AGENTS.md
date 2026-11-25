# AGENTS.md

- Vision, architecture, invariants: [README.md](README.md)
- Prototype scope and phases: [docs/prototype-plan.md](docs/prototype-plan.md)
- How work is done (phase cycle, reviews, definition of done): [docs/development-process.md](docs/development-process.md)
- Decisions: [docs/adr/](docs/adr/README.md) — template in `docs/adr/template.md`
- Phase specs: `docs/specs/` — template in [docs/templates/phase-spec.md](docs/templates/phase-spec.md)
- Independent reviews: `docs/reviews/` — do not read existing files there when writing your own
  review unless explicitly asked.
- Reference databases: [docs/references.md](docs/references.md), sources in `refs/` (`./scripts/fetch-refs.sh`)
- Mainline development: commit and push directly to `main`, also from cloud sessions (no
  feature or session branches). Docs are in English.

## Commands

Setup (once): `cargo install cargo-nextest --locked`. The toolchain is pinned in `rust-toolchain.toml`.

Before every push (definition of done):

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
scripts/check-disallowed.sh
cargo nextest run --workspace
cargo test --doc --workspace
RUSTFLAGS="--cfg loom" CARGO_TARGET_DIR=target/loom cargo test -p nexdb-txn -p nexdb-column -p nexdb-lsm --release --lib loom
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
NEXDB_LSM_TINY=1 cargo nextest run --workspace   # tiny LSM settings everywhere (CI job lsm-tiny)
```

Reproduce a randomized failure: `NEXDB_SEED=<seed> cargo nextest run <test>`.
