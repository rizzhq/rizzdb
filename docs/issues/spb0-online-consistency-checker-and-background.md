---
id: ISS-spb0
title: "Online consistency checker and background scrubbing"
status: planned
priority: P2
milestone: MS-0033
depends: []
created: 2026-12-14
---

# ISS-spb0 — Online consistency checker and background scrubbing

## Goal

Production databases verify themselves after deployment (PostgreSQL `amcheck`, background
scrubbing of checksums). RizzDB checks checksums on read but has no command that verifies a
whole database (WAL vs. manifest vs. `.run` files vs. manifest-registered bitmap/JSON/FTS index
segments vs. `.blb` out-of-row blob files vs. PK ordered unique indexes) and no background scrub
that finds latent corruption before a read does.

When this closes: a read-only `verify` command (CLI and admin API) checks every file's checksums
and cross-structure invariants (index segments and PK ordered unique indexes vs. table rows, `.blb`
references and orphan/missing blobs, manifest vs. files on disk) with bounded memory, a
rate-limited background scrub reports corruption via metrics and logs, and both run in the crash
campaign and the `ISS-5twg` simulator after recovery. The public capability is documented in
`README.md`.
