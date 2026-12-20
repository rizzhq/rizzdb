---
id: MS-0034
title: "PostgreSQL compatibility review: document every difference and decide whether it is a good choice"
status: planned
created: 2026-12-14
---

# MS-0034 — PostgreSQL compatibility review: document every difference and decide whether it is a good choice

## Goal

RizzDB aims at PostgreSQL compatibility for applications and ORMs, not at a clone
([ADR-0058](../adr/0058-layered-sql-dialect-postgresql-compatibility.md)). The
[compatibility matrix](../postgresql-compatibility.md) lists which features exist, but not how a
supported feature behaves differently. Those differences surface one at a time in audits (for
example every integer being `int8` on the wire, or `SUM` result types) and get decided ad hoc.

At the end of this milestone every known behavioural difference from PostgreSQL in a supported
feature is written down in one place, with the case that shows it, its effect on a client, and a
decision: keep it (with the reason it is a good choice for RizzDB), or close it (an issue).

## Exit criteria

Draft, to be agreed with the user before activation:

1. A difference catalogue in `docs/postgresql-compatibility.md` covering at least types and
   literals, expression and aggregate result types, NULL and comparison semantics, casts, DDL
   and constraints, transactions and isolation, catalog introspection, and the wire protocol
   (Describe/Bind/COPY/errors).
2. Each entry has a minimal reproducing statement, the PostgreSQL and RizzDB results (checked on
   the pinned reference PostgreSQL), the client-visible effect, and a decision: `keep` with a
   reason, or `close` with an `ISS-XXXX`.
3. Every `keep` decision that is architectural (e.g. one integer width in storage) is an ADR.
4. Each catalogued difference is covered by a test that pins the documented behaviour (a
   `pg_regress` skip annotation or an in-tree test), so a change in either direction is seen.

## Protocol

Set at activation: which corpora are run against the reference PostgreSQL (the `pg_regress`
files, SQLancer/SQLsmith differentials, the audit probes in `docs/reviews/`), and how a
difference found by a corpus enters the catalogue.

## Scope

In scope: differences in features RizzDB supports today, existing `planned`/`non-goal` annotations
re-checked for whether the decision still holds, and the known PostgreSQL dialect, wire-protocol,
and `EXPLAIN` compatibility gaps queued for this review:

- Catalogue & decisions (`ISS-mqxj`, `ISS-208r`);
- Wire protocol, extended query, and streaming timeout behaviour (`ISS-neax`, `ISS-yryk`,
  `ISS-9qex`);
- SQL dialect, scoping, typing, and literal semantics (`ISS-tvpm`, `ISS-cajm`, `ISS-hn93`,
  `ISS-g946`, `ISS-07x4`, `ISS-vper`, `ISS-y4y6`);
- `EXPLAIN` parity for supported queries (`ISS-33jz`, `ISS-8dq7`).

Out of scope: building missing SQL features (`MS-0023` and later), unless a difference is cheap and
clearly worth closing inside the review.
