---
id: ISS-dxb5
title: "Enforce ADR closeout check in records.py and backfill MS-0028 ADR-0030 amendment"
status: planned
priority: P2
milestone: MS-0031
depends: []
created: 2026-12-14
---

# ISS-dxb5 — Enforce ADR closeout check in records.py and backfill MS-0028 ADR-0030 amendment

## Goal

Non-blocking ADR closeout reminders in `scripts/records.py issue close` allowed architectural
issues (`ISS-7rva` in `MS-0029`, now backfilled as `ADR-0064`; and earlier `MS-0028` issues
`ISS-acg9`, `ISS-d4xj`, `ISS-htvw`) to close without linking or acknowledging an ADR decision.
Backfill the missing `ADR-0030` amendment for `ISS-acg9` (and check `ISS-d4xj`/`ISS-htvw`), and
tighten `scripts/records.py issue close` (e.g., requiring either a linked `ADR-NNNN` or an
explicit `--no-adr "reason"` flag when architectural paths change) so ADR checks cannot be
silently skipped.
