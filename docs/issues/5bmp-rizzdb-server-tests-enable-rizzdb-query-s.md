---
id: ISS-5bmp
title: "rizzdb-server tests enable rizzdb-query's testing feature only through workspace feature unification"
status: done
priority: P2
depends: []
created: 2026-12-15
closed: 2026-12-17
---

# ISS-5bmp — rizzdb-server tests enable rizzdb-query's testing feature only through workspace feature unification

## Goal

`rizzdb-server`'s tests run under the type and value agreement oracle (ADR-0084) only because
another workspace member enables `rizzdb-query`'s `testing` feature: `cargo nextest run -p
rizzdb-server <test>` passed while the same test failed under `--workspace`, so a per-crate
reproduce did not match CI. When this closes, `rizzdb-server`'s dev-dependencies enable
`rizzdb-query/testing` (and any other crate whose tests rely on unification is checked the same
way), so `-p rizzdb-server` runs the oracle.

## Outcome

Every crate's tests built alone now enable the same test features as under `--workspace`.

- **Audit:** `cargo tree -p <crate> -e normal,dev` for all 16 workspace crates. Ten got a
  test feature only by unification: the facade, server and demo shop (no `rizzdb-query/testing`),
  `rizzdb-exec` (no `testing` at all, not even its own), `rizzdb-index`, `rizzdb-lsm` and
  `rizzdb-sync` (no `rizzdb-log/testing`), and the storage and SQL crates plus `rizzdb-model`
  (no `rizzdb-core/type-oracle`).
- **Fix:** the `testing` features chain down the graph (`index`/`lsm` → `log`, `log`/`txn` →
  the type oracle, `exec` → `txn`). The `rizzdb` facade has a `testing` feature forwarding to
  `rizzdb-query/testing`, which the server, the demo shop and `rizzdb-bench`'s `verify` enable
  (the demo shop may only depend on the facade, ADR-0041). `rizzdb-exec` and the facade have a
  self dev-dependency; `rizzdb-sql`, `rizzdb-sync` and `rizzdb-model` have a dev-dependency.
- **Guard:** `cargo xtask check-disallowed` runs `cargo tree -p` per crate and fails if a crate's
  tests alone miss a dependency's test feature; with the server's old manifest it named the
  three missing features. The existing no-dev check still shows no production build enabling one.
- The changed crates' tests pass alone (`-p` each), and `docs/testing.md` states the rule.
