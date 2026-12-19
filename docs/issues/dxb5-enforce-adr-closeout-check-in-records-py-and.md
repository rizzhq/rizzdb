---
id: ISS-dxb5
title: "Enforce ADR closeout check in records.py and backfill MS-0028 ADR-0030 amendment"
status: done
priority: P2
milestone: MS-0031
depends: []
created: 2026-12-14
closed: 2026-12-19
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

## Outcome

Delivered as specified (local gates: `scripts/check-scripts.py`, `scripts/records.py check`, and
`scripts/check-closeout.py --pre-push`):

- Backfilled `ADR-0030` (`docs/adr/0030-online-index-build-and-representation-drops.md`) with a
  dated amendment for `ISS-acg9` documenting synchronous SQL `CREATE [UNIQUE] INDEX` waiting via
  `Engine::wait_index_ready` and cleanup on validation failure/cancellation (cross-linked in
  `ISS-acg9`'s `adrs: [ADR-0030]` front matter).
- Audited `ISS-d4xj` (bounded FTS fallback/delta cap in legacy `FtsStore`, later superseded by
  `ADR-0083` segmented FTS) and `ISS-htvw` (local backtracking-to-Thompson-NFA regex engine swap
  with no contract change); neither requires an ADR.
- Tightened `scripts/records.py issue close` so closing an issue that touches structural paths
  (`STRUCTURAL_HINTS`) with no linked `ADR-NNNN` fails unless an explicit non-empty
  `--no-adr "<reason>"` is passed; updated usage docs and added unit coverage in
  `scripts/tests/records_test.py`.

