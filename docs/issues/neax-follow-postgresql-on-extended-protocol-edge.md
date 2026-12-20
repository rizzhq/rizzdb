---
id: ISS-neax
title: "Follow PostgreSQL on extended-protocol edge cases: re-Execute of a completed portal, Bind/Parse validation, Sync during COPY FROM STDIN"
status: planned
priority: P1
milestone: MS-0034
depends: []
created: 2026-12-14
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
