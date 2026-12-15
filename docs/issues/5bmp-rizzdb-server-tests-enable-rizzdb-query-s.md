---
id: ISS-5bmp
title: "rizzdb-server tests enable rizzdb-query's testing feature only through workspace feature unification"
status: planned
priority: P2
depends: []
created: 2026-12-15
---

# ISS-5bmp — rizzdb-server tests enable rizzdb-query's testing feature only through workspace feature unification

## Goal

`rizzdb-server`'s tests run under the type and value agreement oracle (ADR-0084) only because
another workspace member enables `rizzdb-query`'s `testing` feature: `cargo nextest run -p
rizzdb-server <test>` passed while the same test failed under `--workspace`, so a per-crate
reproduce did not match CI. When this closes, `rizzdb-server`'s dev-dependencies enable
`rizzdb-query/testing` (and any other crate whose tests rely on unification is checked the same
way), so `-p rizzdb-server` runs the oracle.
