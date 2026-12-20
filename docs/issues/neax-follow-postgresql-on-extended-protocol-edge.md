---
id: ISS-neax
title: "Follow PostgreSQL on extended-protocol edge cases: re-Execute of a completed portal, Bind/Parse validation, Sync during COPY FROM STDIN"
status: done
priority: P1
milestone: MS-0034
depends: []
created: 2026-12-14
closed: 2026-12-20
---

# ISS-neax — Follow PostgreSQL on extended-protocol edge cases: re-Execute of a completed portal, Bind/Parse validation, Sync during COPY FROM STDIN

## Goal

Found by the MS-0032 closeout audit ([review](../reviews/2026-12-14-claude.md)) (pgwire domain).

- Executing a portal again after it completed returns "portal does not exist" and aborts the
  transaction; PostgreSQL returns no further rows.
- Bind accepts extra parameters and invalid result-format codes; re-Parse of an existing named
  statement silently replaces it (PostgreSQL: `42P05`).
- A Sync sent during extended-protocol `COPY FROM STDIN` fails the COPY; PostgreSQL ignores it
  until CopyDone/CopyFail.

Done when each case matches PostgreSQL over the wire and has a protocol test.

## Outcome

Aligned extended-protocol portal, `Parse`, `Bind`, and `COPY FROM STDIN` edge cases with
PostgreSQL 19:

- **Completed portal retention (`crates/rizzdb-server/src/protocol.rs`):** Added
  `PortalResult::Completed { is_query }` so completed portals stay alive (with zero retained row
  memory) until `Close`, re-`Bind` of `""`, or transaction end: re-`Execute` on a completed query
  portal returns `CommandComplete("SELECT 0")` without aborting the transaction (and `Describe('P')`
  keeps returning `RowDescription`), while re-`Execute` on a completed command portal fails with
  SQLSTATE `55000` (`portal "..." cannot be run`).
- **`Parse` and `Bind` validation (`crates/rizzdb-server/src/protocol.rs`, `wire.rs`):** Re-`Parse`
  of an existing named statement fails with `42P05`; re-`Bind` of an existing named portal fails
  with `42P03`; `Bind` parameter count mismatch and invalid param/result format counts fail with
  `08P01`; invalid format codes (outside `0`/`1`) fail with `22023`.
- **`Sync` during extended `COPY FROM STDIN` (`crates/rizzdb-server/src/copy.rs`):** `CopyWireIter`
  and `drain_copy_in` ignore `Sync` (`'S'`) alongside `Flush` (`'H'`) until `CopyDone`/`CopyFail`.
- Added 10-case protocol test `pgwire_extended_protocol_edge_cases_match_postgresql` in
  `crates/rizzdb-server/tests/suite/pgwire_extended.rs` (69/69 `rizzdb-server` tests passing).
- Gate: `scripts/check-closeout.py --pre-push`.
