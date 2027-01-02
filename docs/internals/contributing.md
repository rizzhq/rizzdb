# Local Build & Verification Setup

For our contribution policy, bug-reporting guidelines, and security reporting, see
[`CONTRIBUTING.md`](../../CONTRIBUTING.md) and [`SECURITY.md`](../../SECURITY.md).

## Requirements

- Rust toolchain (auto-selected by [`rust-toolchain.toml`](../../rust-toolchain.toml))
- Python 3.12+
- `cargo-nextest` (`cargo install cargo-nextest --locked`)
- Optional fast linker (`mold` or `lld`), auto-detected by
  [`scripts/check-closeout.py`](../../scripts/check-closeout.py)

## Common Commands

```bash
# Build and run the server
cargo run --release --bin rizzdb-server -- --data ./data --listen 127.0.0.1:5432

# Fast iteration on a single crate
cargo nextest run -p rizzdb-txn --profile ci

# Local push gate (fmt, clippy, xtask lints, fast nextest, compat smoke)
scripts/check-closeout.py --pre-push
```

For deeper verification tiers (`--pre-nightly`, `--differentials`, `loom`, `shuttle`, `cargo-kani`,
live PostgreSQL 19, and ORM suites), see [Testing & Verification](testing.md).
